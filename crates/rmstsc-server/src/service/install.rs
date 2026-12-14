//! `rmstsc-server install` and `uninstall`: what they put on the machine and take off it again,
//! through [`InstallTarget`] (the machine itself, [`ThisMachine`], through `rmstsc-platform`; a
//! fake in tests).
//!
//! `install` puts exactly these there:
//! - the data directory (default `%ProgramData%\rmstsc-server`), its access list replaced by one
//!   for the system and administrators only (an existing directory keeps its files);
//! - the service [`super::SERVICE_NAME`] in the service manager (which keeps it under
//!   `HKLM\SYSTEM\CurrentControlSet\Services\rmstsc-server`; nothing else is written to the
//!   registry): automatic start, `LocalSystem`, restart on failure, its command line this program
//!   with `service` and the options given;
//! - with `--firewall` only: the inbound rules [`FIREWALL_TCP_RULE`] and, unless UDP is off,
//!   [`FIREWALL_UDP_RULE`], for this program on the service's port;
//! - with `--allow-ctrl-alt-del` only: the machine's policy "software secure attention sequence"
//!   (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`, value
//!   `SoftwareSASGeneration`) set so that services may simulate Ctrl+Alt+Del (1, or 3 where ease
//!   of access programs were allowed before), after its previous value (or that it was absent) is
//!   written to [`SAS_POLICY_RECORD`] in the data directory. The policy is the machine owner's
//!   decision, so nothing touches it without the flag.
//!
//! `uninstall` removes the service (stopping it first); if [`SAS_POLICY_RECORD`] is in the data
//! directory, it puts the policy back exactly as recorded (the value, or no value) and removes
//! the record; with `--firewall`, the two rules by name; with `--remove-data`, the files the service makes in the data directory
//! ([`DATA_FILES`]) and then the directory if that left it empty. The data directory is kept by
//! default, since it holds the certificate whose fingerprint clients remember.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rmstsc_platform::install::{FirewallRule, Protocol, ServiceSpec};

use super::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME};

/// The inbound TCP rule `install --firewall` adds.
pub const FIREWALL_TCP_RULE: &str = "rmstsc-server-TCP-In";
/// The inbound UDP rule `install --firewall` adds (the graphics' side channel).
pub const FIREWALL_UDP_RULE: &str = "rmstsc-server-UDP-In";
/// The files the service and its agents make in the data directory.
pub const DATA_FILES: [&str; 6] = ["server-cert.pem", "server-key.pem", "service.log", "service.log.1", "agent.log", "agent.log.1"];
/// Where `install --allow-ctrl-alt-del` records the policy's previous value, in the data directory.
pub const SAS_POLICY_RECORD: &str = "sas-policy-before.txt";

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
}

/// What `uninstall` is asked for.
#[derive(Clone, Debug)]
pub struct UninstallOptions {
    pub data_dir: PathBuf,
    /// Remove the firewall rules.
    pub firewall: bool,
    /// Remove the service's files and, if then empty, the data directory.
    pub remove_data: bool,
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

/// The firewall rules for `options` (TCP, and UDP unless it is off).
pub fn firewall_rules(options: &InstallOptions) -> Vec<FirewallRule> {
    let rule = |name: &str, protocol| FirewallRule {
        name: name.to_owned(),
        program: options.program.clone(),
        protocol,
        port: options.port,
        any_network: options.any_network,
    };
    let mut rules = vec![rule(FIREWALL_TCP_RULE, Protocol::Tcp)];
    if options.udp {
        rules.push(rule(FIREWALL_UDP_RULE, Protocol::Udp));
    }
    rules
}

/// Installs the service; what was done, one line each. Refuses, changing nothing, when the
/// service is registered already. A firewall rule that cannot be added undoes the service and the
/// rules added before it (the data directory stays: it may hold a kept certificate).
pub fn install(target: &mut dyn InstallTarget, options: &InstallOptions) -> anyhow::Result<Vec<String>> {
    if target.service_exists(SERVICE_NAME)? {
        anyhow::bail!("the service {SERVICE_NAME} is installed already; run `rmstsc-server uninstall` first");
    }
    let mut done = Vec::new();
    target.create_private_dir(&options.data_dir)?;
    done.push(format!("data directory {} (SYSTEM and Administrators only)", options.data_dir.display()));
    let spec = service_spec(options);
    target.create_service(&spec)?;
    done.push(format!("service {SERVICE_NAME} (automatic start, LocalSystem, restarted on failure)"));
    if options.firewall {
        let mut added: Vec<String> = Vec::new();
        for rule in firewall_rules(options) {
            if let Err(error) = target.add_firewall_rule(&rule) {
                for name in &added {
                    let _ = target.remove_firewall_rule(name);
                }
                let _ = target.delete_service(SERVICE_NAME);
                return Err(anyhow::Error::new(error).context(format!("cannot add the firewall rule {}; the service was removed again", rule.name)));
            }
            done.push(format!("firewall rule {} (inbound, port {})", rule.name, rule.port));
            added.push(rule.name);
        }
    }
    if options.allow_ctrl_alt_del {
        match allow_ctrl_alt_del(target, &options.data_dir) {
            Ok(line) => done.push(line),
            Err(error) => {
                if options.firewall {
                    for rule in firewall_rules(options) {
                        let _ = target.remove_firewall_rule(&rule.name);
                    }
                }
                let _ = target.delete_service(SERVICE_NAME);
                return Err(error.context("cannot let services simulate Ctrl+Alt+Del; the service (and its firewall rules) were removed again"));
            }
        }
    }
    Ok(done)
}

/// Records the policy's value, then sets it to allow services. A record left by an earlier
/// install that was never uninstalled is kept: it holds the value from before rmstsc touched it.
fn allow_ctrl_alt_del(target: &mut dyn InstallTarget, data_dir: &Path) -> anyhow::Result<String> {
    use rmstsc_platform::session::sas::{allowing_services, allows_services};
    let record = data_dir.join(SAS_POLICY_RECORD);
    let current = target.sas_policy()?;
    let recorded_now = target.read_file(&record)?.is_none();
    if recorded_now {
        target.write_file(&record, &sas_record(current))?;
    }
    if allows_services(current) {
        return Ok(format!("the Ctrl+Alt+Del policy already allows services (SoftwareSASGeneration {}); recorded in {}", current.unwrap_or(0), record.display()));
    }
    let value = allowing_services(current);
    if let Err(error) = target.set_sas_policy(Some(value)) {
        // Only a record written just now goes: an older one still holds the value to restore.
        if recorded_now {
            let _ = target.remove_file(&record);
        }
        return Err(error.into());
    }
    let before = current.map_or_else(|| "absent".to_owned(), |v| v.to_string());
    Ok(format!("the Ctrl+Alt+Del policy SoftwareSASGeneration set to {value} (was {before}; recorded in {}, restored by uninstall)", record.display()))
}

/// Uninstalls the service; what was done, one line each.
pub fn uninstall(target: &mut dyn InstallTarget, options: &UninstallOptions) -> anyhow::Result<Vec<String>> {
    let mut done = Vec::new();
    if target.delete_service(SERVICE_NAME)? {
        done.push(format!("removed the service {SERVICE_NAME}"));
    } else {
        done.push(format!("the service {SERVICE_NAME} was not installed"));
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
        for name in [FIREWALL_TCP_RULE, FIREWALL_UDP_RULE] {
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
