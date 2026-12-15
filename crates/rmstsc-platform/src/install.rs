//! Installing the server's service (plan 6): registering it with the service manager and removing
//! it again, its data directory closed to everyone but the system and administrators, and its
//! firewall rules. Windows: the service control manager (`CreateServiceW`, `DeleteService`), a
//! protected access list on the directory, and `netsh advfirewall`. Every other OS: `Unsupported`.
//!
//! For serving Windows sessions also: keys under `HKEY_LOCAL_MACHINE` read, created and removed
//! ([`read_machine_key`], [`create_machine_key`], [`delete_machine_key`]; the registry functions),
//! a driver package added to and removed from the driver store and its devices removed
//! (`pnputil`), a directory the system's service accounts may read
//! ([`create_service_readable_dir`]), and a service restarted with the services that depend on it
//! ([`restart_service_forced`], PowerShell's `Restart-Service -Force`). Opt-in: a certificate
//! added to and removed from the local machine's certificate stores ([`add_to_machine_store`],
//! [`remove_from_machine_store`]; CryptoAPI's system stores).
//!
//! Every function here changes the machine and needs an elevated administrator (Windows refuses
//! with `PermissionDenied` otherwise), except the queries ([`service_exists`],
//! [`firewall_rule_exists`], [`read_machine_key`], [`driver_packages`]) and [`program_data_dir`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A service to register: run as `LocalSystem` in its own process, started automatically with
/// the system, restarted when it fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceSpec {
    /// The service's key name (`sc query <name>`).
    pub name: String,
    /// What the Services console shows.
    pub display_name: String,
    pub description: String,
    /// A full path.
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// How the service manager restarts a failed service: after each of the first three failures,
/// after these delays; the count of failures starts over after a day without one. A service that
/// stops with an error counts as failed, not only one that crashes.
pub const RESTART_DELAYS: [Duration; 3] = [Duration::from_secs(5), Duration::from_secs(5), Duration::from_secs(60)];
/// After this long without a failure the service manager counts failures from zero again.
pub const FAILURE_RESET: Duration = Duration::from_secs(24 * 60 * 60);

/// Registers `spec` with the service manager: automatic start, `LocalSystem`, restart on failure
/// ([`RESTART_DELAYS`]). Does not start it. `AlreadyExists` when a service of that name exists.
pub fn create_service(spec: &ServiceSpec) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::create_service(spec)
    }
    #[cfg(not(windows))]
    {
        let _ = spec;
        Err(unsupported())
    }
}

/// Starts the registered service `name`.
pub fn start_service(name: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::start_service(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(unsupported())
    }
}

/// Stops the service `name` if it runs (waiting at most `stop_within` for it to stop) and removes
/// it from the service manager. `Ok(false)` when there is no such service.
pub fn delete_service(name: &str, stop_within: Duration) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::install::delete_service(name, stop_within)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, stop_within);
        Err(unsupported())
    }
}

/// Whether a service named `name` is registered.
pub fn service_exists(name: &str) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::install::service_exists(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(unsupported())
    }
}

/// Creates the directory `path` (and its parents) if needed and gives it an access list of its
/// own, inherited by everything made in it: full control for the system (`SYSTEM`) and the
/// administrators group, nobody else, nothing inherited from the parent. An existing directory
/// gets the same list (and so does what it holds).
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::create_private_dir(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// The system-wide directory for programs' data: `%ProgramData%` on Windows. `None` elsewhere or
/// when the environment names no absolute one.
pub fn program_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("ProgramData").map(PathBuf::from).filter(|p| p.is_absolute())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// The transport a firewall rule lets in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// An inbound rule that lets one program be reached on one local port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirewallRule {
    /// Also how the rule is found and removed again: unique to the program, without spaces.
    pub name: String,
    pub program: PathBuf,
    pub protocol: Protocol,
    pub port: u16,
    /// For networks of every kind; otherwise only private and domain networks (Windows'
    /// profiles), as the server's own address filter allows by default.
    pub any_network: bool,
}

/// Adds `rule` (inbound, allow).
pub fn add_firewall_rule(rule: &FirewallRule) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::add_firewall_rule(rule)
    }
    #[cfg(not(windows))]
    {
        let _ = rule;
        Err(unsupported())
    }
}

/// Removes every rule named `name`. `Ok(false)` when there is none.
pub fn remove_firewall_rule(name: &str) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::install::remove_firewall_rule(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(unsupported())
    }
}

/// Whether a firewall rule named `name` exists.
pub fn firewall_rule_exists(name: &str) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::install::firewall_rule_exists(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(unsupported())
    }
}

/// The type number of a string value (`REG_SZ`).
pub const REG_SZ: u32 = 1;
/// The type number of a 32-bit number (`REG_DWORD`).
pub const REG_DWORD: u32 = 4;

/// A registry value. Strings and 32-bit numbers are what install writes; every other value (and a
/// string that would not come back byte for byte) is kept as its type number and bytes, so a key
/// can be copied exactly. One exception, Windows': a `REG_SZ` stored without its terminating NUL
/// is sometimes read with one added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryValue {
    /// `REG_DWORD`.
    Dword(u32),
    /// `REG_SZ`.
    String(String),
    /// Any other type, as it is stored.
    Other { kind: u32, data: Vec<u8> },
}

impl RegistryValue {
    /// The value from its type number and its bytes as the registry stores them.
    pub fn from_raw(kind: u32, data: Vec<u8>) -> Self {
        match kind {
            REG_DWORD if data.len() == 4 => Self::Dword(u32::from_le_bytes([data[0], data[1], data[2], data[3]])),
            REG_SZ if data.len().is_multiple_of(2) => {
                let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                // Exactly one terminating NUL and none inside: anything else is kept as bytes.
                match units.split_last() {
                    Some((0, text)) if !text.contains(&0) => match String::from_utf16(text) {
                        Ok(text) => Self::String(text),
                        Err(_) => Self::Other { kind, data },
                    },
                    _ => Self::Other { kind, data },
                }
            }
            _ => Self::Other { kind, data },
        }
    }

    /// The type number and the bytes to store.
    pub fn to_raw(&self) -> (u32, Vec<u8>) {
        match self {
            Self::Dword(value) => (REG_DWORD, value.to_le_bytes().to_vec()),
            Self::String(text) => (REG_SZ, text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()),
            Self::Other { kind, data } => (*kind, data.clone()),
        }
    }
}

/// A registry key: its values (the default value's name is empty) and its subkeys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistryKey {
    pub values: BTreeMap<String, RegistryValue>,
    pub subkeys: BTreeMap<String, RegistryKey>,
}

impl RegistryKey {
    /// The value `name`, compared as the registry does (ignoring ASCII case).
    pub fn value(&self, name: &str) -> Option<&RegistryValue> {
        self.values.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }

    /// The subkey `name`, ignoring ASCII case.
    pub fn subkey(&self, name: &str) -> Option<&RegistryKey> {
        self.subkeys.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, k)| k)
    }
}

/// One write into a key being created, in the order given: a subkey (a path relative to the key,
/// empty for the key itself) made if missing, or a value set in one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryWrite {
    Key { subkey: String },
    Value { subkey: String, name: String, value: RegistryValue },
}

/// The key `path` under `HKEY_LOCAL_MACHINE` with its values and all its subkeys; `None` when
/// there is no such key.
pub fn read_machine_key(path: &str) -> io::Result<Option<RegistryKey>> {
    #[cfg(windows)]
    {
        crate::windows::registry::read_key(crate::windows::registry::Root::LocalMachine, path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Creates the key `path` under `HKEY_LOCAL_MACHINE` (its parent must exist) and makes `writes`
/// in it, in order. `AlreadyExists`, with nothing written, when the key exists. A write that fails
/// removes the key again, with everything written into it.
pub fn create_machine_key(path: &str, writes: &[RegistryWrite]) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::registry::create_key(crate::windows::registry::Root::LocalMachine, path, writes)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, writes);
        Err(unsupported())
    }
}

/// Removes the key `path` under `HKEY_LOCAL_MACHINE` with its values and subkeys. `Ok(false)` when
/// there is no such key.
pub fn delete_machine_key(path: &str) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::registry::delete_key(crate::windows::registry::Root::LocalMachine, path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Adds the driver package of `inf` to the driver store and installs it on matching devices
/// (`pnputil /add-driver <inf> /install`); its published name (`oemNN.inf`). The error carries
/// `pnputil`'s output when it refuses the package.
pub fn add_driver_package(inf: &Path) -> io::Result<String> {
    #[cfg(windows)]
    {
        crate::windows::install::add_driver_package(inf)
    }
    #[cfg(not(windows))]
    {
        let _ = inf;
        Err(unsupported())
    }
}

/// The published names (`oemNN.inf`) of the packages in the driver store whose original name is
/// `original_name` (compared ignoring ASCII case), from `pnputil /enum-drivers`.
pub fn driver_packages(original_name: &str) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    {
        crate::windows::install::driver_packages(original_name)
    }
    #[cfg(not(windows))]
    {
        let _ = original_name;
        Err(unsupported())
    }
}

/// Removes every device whose instance id starts with `instance_prefix` (ignoring ASCII case),
/// from `pnputil /enum-devices` and `pnputil /remove-device`; the ids removed.
pub fn remove_devices(instance_prefix: &str) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    {
        crate::windows::install::remove_devices(instance_prefix)
    }
    #[cfg(not(windows))]
    {
        let _ = instance_prefix;
        Err(unsupported())
    }
}

/// Removes the package `published_name` (`oemNN.inf`) from the driver store, uninstalling it from
/// devices (`pnputil /delete-driver <name> /uninstall /force`). The error carries `pnputil`'s
/// output.
pub fn delete_driver_package(published_name: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::delete_driver_package(published_name)
    }
    #[cfg(not(windows))]
    {
        let _ = published_name;
        Err(unsupported())
    }
}

/// Creates the directory `path` (and its parents) if needed and replaces its access list:
/// full control for the system and the administrators group, read and execute for the
/// `LOCAL SERVICE` and `NETWORK SERVICE` accounts, nothing inherited from the parent, all of it
/// inherited by what is made in it.
pub fn create_service_readable_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::create_service_readable_dir(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Stops the service `name`, and the services that depend on it, and starts them again
/// (PowerShell's `Restart-Service -Force`).
pub fn restart_service_forced(name: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::install::restart_service_forced(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(unsupported())
    }
}

/// Whether the local machine's certificate store `store` (`Root`, `TrustedPublisher`) holds the
/// certificate whose SHA-1 thumbprint is `sha1`.
pub fn machine_store_contains(store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::cert_store::machine_store_contains(store, sha1)
    }
    #[cfg(not(windows))]
    {
        let _ = (store, sha1);
        Err(unsupported())
    }
}

/// Adds the certificate `der` to the local machine's store `store`; an error when it is there
/// already.
pub fn add_to_machine_store(store: &str, der: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::cert_store::add_to_machine_store(store, der)
    }
    #[cfg(not(windows))]
    {
        let _ = (store, der);
        Err(unsupported())
    }
}

/// Removes the certificate whose SHA-1 thumbprint is `sha1` from the local machine's store
/// `store`. `Ok(false)` when it is not there.
pub fn remove_from_machine_store(store: &str, sha1: &[u8; 20]) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::cert_store::remove_from_machine_store(store, sha1)
    }
    #[cfg(not(windows))]
    {
        let _ = (store, sha1);
        Err(unsupported())
    }
}

/// Whether `text` is a driver store's published name: `oem<digits>.inf`, any case.
fn is_published_name(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.strip_prefix("oem").and_then(|rest| rest.strip_suffix(".inf")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The value of a `pnputil` line `<label>: <value>`, trimmed; the label is localised, so only
/// the value is looked at.
fn line_value(line: &str) -> Option<&str> {
    line.split_once(':').map(|(_, value)| value.trim())
}

/// The published name in `pnputil /add-driver`'s output (`Published Name: oem12.inf`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_published_name(output: &str) -> Option<String> {
    output.lines().filter_map(line_value).find(|value| is_published_name(value)).map(str::to_owned)
}

/// The published names of the packages in `pnputil /enum-drivers`' output whose original name is
/// `original_name`. Each package is a block of lines; its published name is the value of the form
/// `oemNN.inf`, its original name another value ending in `.inf`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_driver_packages(output: &str, original_name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut published: Option<&str> = None;
    let mut original_matches = false;
    let mut finish = |published: &mut Option<&str>, original_matches: &mut bool| {
        if let (Some(name), true) = (published.take(), *original_matches) {
            found.push(name.to_owned());
        }
        *original_matches = false;
    };
    for line in output.lines() {
        if line.trim().is_empty() {
            finish(&mut published, &mut original_matches);
            continue;
        }
        let Some(value) = line_value(line) else { continue };
        if is_published_name(value) {
            // A second published name without a blank line between starts the next package.
            if published.is_some() {
                finish(&mut published, &mut original_matches);
            }
            published = Some(value);
        } else if value.eq_ignore_ascii_case(original_name) {
            original_matches = true;
        }
    }
    finish(&mut published, &mut original_matches);
    found
}

/// The instance ids in `pnputil /enum-devices`' output that start with `prefix` (ignoring ASCII
/// case).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_device_ids(output: &str, prefix: &str) -> Vec<String> {
    let prefix = prefix.to_ascii_lowercase();
    let mut ids: Vec<String> = Vec::new();
    for value in output.lines().filter_map(line_value) {
        if value.to_ascii_lowercase().starts_with(&prefix) && !ids.iter().any(|id| id.eq_ignore_ascii_case(value)) {
            ids.push(value.to_owned());
        }
    }
    ids
}

#[cfg(not(windows))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "installing a service is supported on Windows only")
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn other_systems_install_nothing() {
        let unsupported = Some(io::ErrorKind::Unsupported);
        let spec = ServiceSpec {
            name: "rmstsc-test".into(),
            display_name: "test".into(),
            description: "test".into(),
            program: "/bin/true".into(),
            args: Vec::new(),
        };
        assert_eq!(create_service(&spec).err().map(|e| e.kind()), unsupported);
        assert_eq!(start_service("rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(delete_service("rmstsc-test", Duration::ZERO).err().map(|e| e.kind()), unsupported);
        assert_eq!(service_exists("rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(create_private_dir(Path::new("/tmp/rmstsc-test")).err().map(|e| e.kind()), unsupported);
        let rule = FirewallRule { name: "rmstsc-test".into(), program: "/bin/true".into(), protocol: Protocol::Tcp, port: 1, any_network: false };
        assert_eq!(add_firewall_rule(&rule).err().map(|e| e.kind()), unsupported);
        assert_eq!(remove_firewall_rule("rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(firewall_rule_exists("rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(program_data_dir(), None);
        assert_eq!(read_machine_key("SOFTWARE\\rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(create_machine_key("SOFTWARE\\rmstsc-test", &[]).err().map(|e| e.kind()), unsupported);
        assert_eq!(delete_machine_key("SOFTWARE\\rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(add_driver_package(Path::new("/tmp/x.inf")).err().map(|e| e.kind()), unsupported);
        assert_eq!(driver_packages("x.inf").err().map(|e| e.kind()), unsupported);
        assert_eq!(remove_devices("SWD\\X").err().map(|e| e.kind()), unsupported);
        assert_eq!(delete_driver_package("oem1.inf").err().map(|e| e.kind()), unsupported);
        assert_eq!(create_service_readable_dir(Path::new("/tmp/rmstsc-test")).err().map(|e| e.kind()), unsupported);
        assert_eq!(restart_service_forced("rmstsc-test").err().map(|e| e.kind()), unsupported);
        assert_eq!(machine_store_contains("Root", &[0; 20]).err().map(|e| e.kind()), unsupported);
        assert_eq!(add_to_machine_store("Root", &[]).err().map(|e| e.kind()), unsupported);
        assert_eq!(remove_from_machine_store("Root", &[0; 20]).err().map(|e| e.kind()), unsupported);
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn registry_values_keep_their_bytes() {
        assert_eq!(RegistryValue::from_raw(REG_DWORD, vec![0x3f, 0x0d, 0, 0]), RegistryValue::Dword(3391));
        let text = RegistryValue::String("tdtcp".into());
        let (kind, data) = text.to_raw();
        assert_eq!((kind, data.len()), (REG_SZ, 12), "five UTF-16 units and a NUL");
        assert_eq!(RegistryValue::from_raw(kind, data), text);
        assert_eq!(RegistryValue::from_raw(REG_SZ, vec![0, 0]), RegistryValue::String(String::new()));
        // Strings that would not come back byte for byte, a DWORD of the wrong size and any other
        // type are kept as bytes.
        for (kind, data) in [(REG_SZ, vec![b'a', 0]), (REG_SZ, vec![b'a', 0, 0, 0, 0, 0]), (REG_SZ, vec![]), (REG_DWORD, vec![1, 2]), (3, vec![1, 2, 3])] {
            let value = RegistryValue::from_raw(kind, data.clone());
            assert_eq!(value, RegistryValue::Other { kind, data: data.clone() });
            assert_eq!(value.to_raw(), (kind, data));
        }
    }

    #[test]
    fn pnputil_output_is_read_by_its_values_not_its_labels() {
        let added = "Microsoft PnP Utility\r\n\r\nAdding driver package:  IronRdpIdd.inf\r\nDriver package added successfully.\r\nPublished Name:         oem42.inf\r\n";
        assert_eq!(parse_published_name(added).as_deref(), Some("oem42.inf"));
        assert_eq!(parse_published_name("Adding driver package:  IronRdpIdd.inf\r\nFailed to add driver package: access denied.\r\n"), None);

        let drivers = "Microsoft PnP Utility\r\n\r\n\
            Published Name:     oem3.inf\r\nOriginal Name:      prnms001.inf\r\nProvider Name:      Microsoft\r\n\r\n\
            Nom publié :        oem17.inf\r\nNom d'origine :     IronRdpIdd.inf\r\nNom du fournisseur : IronRDP\r\n\r\n\
            Published Name:     oem18.inf\r\nOriginal Name:      ironrdpidd.inf\r\n";
        assert_eq!(parse_driver_packages(drivers, "ironrdpidd.inf"), ["oem17.inf", "oem18.inf"], "localised labels, any case");
        assert!(parse_driver_packages(drivers, "other.inf").is_empty());

        let devices = "Instance ID:  SWD\\REMOTEDISPLAYENUM\\IRONRDPIDD&SESSIONID_0002\r\nDevice Description: IronRDP\r\n\r\n\
            Instance ID:  SWD\\REMOTEDISPLAYENUM\\RdpIdd_IndirectDisplay&SessionId_0001\r\n\r\n\
            Instance ID:  swd\\remotedisplayenum\\ironrdpidd&sessionid_0004\r\n";
        assert_eq!(
            parse_device_ids(devices, "SWD\\REMOTEDISPLAYENUM\\IRONRDPIDD"),
            ["SWD\\REMOTEDISPLAYENUM\\IRONRDPIDD&SESSIONID_0002", "swd\\remotedisplayenum\\ironrdpidd&sessionid_0004"],
            "only our driver's devices: Windows' own remote display stays"
        );
    }
}
