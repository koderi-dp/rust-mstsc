//! Installing the server's service (plan 6): registering it with the service manager and removing
//! it again, its data directory closed to everyone but the system and administrators, and its
//! firewall rules. Windows: the service control manager (`CreateServiceW`, `DeleteService`), a
//! protected access list on the directory, and `netsh advfirewall`. Every other OS: `Unsupported`.
//!
//! Every function here changes the machine and needs an elevated administrator (Windows refuses
//! with `PermissionDenied` otherwise), except the queries ([`service_exists`],
//! [`firewall_rule_exists`]) and [`program_data_dir`].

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
    }
}
