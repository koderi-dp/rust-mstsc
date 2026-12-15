//! Installing a service on Windows, for `crate::install`.
//!
//! - The service control manager: `CreateServiceW` (own process, automatic start, `LocalSystem`),
//!   then `ChangeServiceConfig2W` for the description and the restart-on-failure actions (with
//!   `SERVICE_CONFIG_FAILURE_ACTIONS_FLAG`, so a stop with an error counts as a failure too).
//! - The data directory's access list from SDDL: `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`, a protected
//!   DACL (nothing inherited from the parent) with full control for `SYSTEM` and the
//!   administrators group, inherited by files and folders made in it.
//! - Firewall rules through `netsh advfirewall firewall`, found by their name.
//! - The display driver's directory: `D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;LS)
//!   (A;OICI;0x1200a9;;;NS)`, the private list plus read and execute for the service accounts.
//! - Driver packages and their devices through `pnputil` (its output is read by its values, not
//!   its labels, which are localised); a service restarted with its dependents through
//!   PowerShell's `Restart-Service -Force`.

use std::ffi::OsString;
use std::io;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, ERROR_SERVICE_MARKED_FOR_DELETE,
    ERROR_SERVICE_NOT_ACTIVE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW,
    QueryServiceStatus, QueryServiceStatusEx, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SC_STATUS_PROCESS_INFO, SERVICE_ALL_ACCESS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
    SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW,
    SERVICE_QUERY_STATUS, SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::install::{FAILURE_RESET, FirewallRule, Protocol, RESTART_DELAYS, ServiceSpec};
use crate::windows::launch::command_line;
use crate::windows::session::{io_error, is_win32, wide};

/// `DELETE`, the standard right to remove an object.
const DELETE: u32 = 0x0001_0000;
/// The data directory's access list.
const PRIVATE_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// A service manager or service handle, closed on drop.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenSCManagerW, OpenServiceW or CreateServiceW, is owned by
        // this value alone and is closed only here.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// A missing privilege or right as `PermissionDenied`, with a hint.
fn sc_error(error: &windows::core::Error) -> io::Error {
    let io = io_error(error);
    if io.kind() == io::ErrorKind::PermissionDenied {
        io::Error::new(io::ErrorKind::PermissionDenied, "access denied by the service manager: run this from an elevated (administrator) prompt")
    } else {
        io
    }
}

fn open_manager(access: u32) -> io::Result<ScHandle> {
    // SAFETY: null machine and database names mean this machine's active database; the handle
    // returned is owned right after.
    let handle = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map_err(|e| sc_error(&e))?;
    Ok(ScHandle(handle))
}

/// The service `name`, or `None` when there is none.
fn open_service(manager: &ScHandle, name: &str, access: u32) -> io::Result<Option<ScHandle>> {
    let name = wide(name.as_ref())?;
    // SAFETY: the manager handle is open; the name is NUL-terminated UTF-16 that outlives the
    // call; the handle returned is owned right after.
    match unsafe { OpenServiceW(manager.0, PCWSTR(name.as_ptr()), access) } {
        Ok(handle) => Ok(Some(ScHandle(handle))),
        Err(e) if is_win32(&e, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(sc_error(&e)),
    }
}

pub fn create_service(spec: &ServiceSpec) -> io::Result<()> {
    let manager = open_manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let name = wide(spec.name.as_ref())?;
    let display = wide(spec.display_name.as_ref())?;
    let binary = wide(&command_line(spec.program.as_os_str(), &spec.args))?;
    // SAFETY: the manager handle is open; every string is NUL-terminated UTF-16 that outlives the
    // call; null load order group, tag, dependencies, account (LocalSystem) and password. The
    // handle returned is owned right after.
    let service = unsafe {
        CreateServiceW(
            manager.0,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(binary.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };
    let service = match service {
        Ok(handle) => ScHandle(handle),
        Err(e) if is_win32(&e, ERROR_SERVICE_EXISTS) => {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("a service named {} exists already", spec.name)));
        }
        Err(e) => return Err(sc_error(&e)),
    };
    if let Err(error) = configure(&service, spec) {
        // Not half installed: the service goes again.
        // SAFETY: the handle is open with SERVICE_ALL_ACCESS (DELETE among it).
        let _ = unsafe { DeleteService(service.0) };
        return Err(error);
    }
    Ok(())
}

/// The description and the restart-on-failure actions.
fn configure(service: &ScHandle, spec: &ServiceSpec) -> io::Result<()> {
    let mut description = wide(spec.description.as_ref())?;
    let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(description.as_mut_ptr()) };
    // SAFETY: the handle is open with SERVICE_ALL_ACCESS (SERVICE_CHANGE_CONFIG among it); `info`
    // and the string it points to outlive the call.
    unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some(std::ptr::from_ref(&info).cast())) }.map_err(|e| sc_error(&e))?;

    let mut actions = RESTART_DELAYS.map(|delay| SC_ACTION { Type: SC_ACTION_RESTART, Delay: u32::try_from(delay.as_millis()).unwrap_or(u32::MAX) });
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: u32::try_from(FAILURE_RESET.as_secs()).unwrap_or(u32::MAX),
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: u32::try_from(actions.len()).unwrap_or(0),
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: as above; `failure` and the actions it points to outlive the call; null reboot
    // message and command leave those unchanged.
    unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some(std::ptr::from_ref(&failure).cast())) }
        .map_err(|e| sc_error(&e))?;
    let flag = SERVICE_FAILURE_ACTIONS_FLAG { fFailureActionsOnNonCrashFailures: true.into() };
    // SAFETY: as above; `flag` outlives the call.
    unsafe { ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, Some(std::ptr::from_ref(&flag).cast())) }
        .map_err(|e| sc_error(&e))?;
    Ok(())
}

pub fn start_service(name: &str) -> io::Result<()> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let service = open_service(&manager, name, SERVICE_START)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no service named {name}")))?;
    // SAFETY: the handle is open with SERVICE_START; no arguments.
    match unsafe { StartServiceW(service.0, None) } {
        Ok(()) => Ok(()),
        Err(e) if is_win32(&e, ERROR_SERVICE_ALREADY_RUNNING) => Ok(()),
        Err(e) => Err(sc_error(&e)),
    }
}

fn query_status(service: &ScHandle) -> io::Result<SERVICE_STATUS> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is open with SERVICE_QUERY_STATUS; `status` is a valid place for the answer.
    unsafe { QueryServiceStatus(service.0, &mut status) }.map_err(|e| sc_error(&e))?;
    Ok(status)
}

pub fn delete_service(name: &str, stop_within: Duration) -> io::Result<bool> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let Some(service) = open_service(&manager, name, SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE)? else { return Ok(false) };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is open with SERVICE_STOP; `status` is a valid place for the answer.
    match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } {
        Ok(()) => {
            let started = Instant::now();
            while query_status(&service)?.dwCurrentState != SERVICE_STOPPED {
                if started.elapsed() >= stop_within {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, format!("the service {name} did not stop within {stop_within:?}")));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        Err(e) if is_win32(&e, ERROR_SERVICE_NOT_ACTIVE) => {}
        Err(e) => return Err(sc_error(&e)),
    }
    // SAFETY: the handle is open with DELETE.
    match unsafe { DeleteService(service.0) } {
        Ok(()) => Ok(true),
        Err(e) if is_win32(&e, ERROR_SERVICE_MARKED_FOR_DELETE) => Ok(true),
        Err(e) => Err(sc_error(&e)),
    }
}

pub fn service_process_id(name: &str) -> io::Result<Option<u32>> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let service = open_service(&manager, name, SERVICE_QUERY_STATUS)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no service named {name}")))?;
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    // SAFETY: `status` is a plain structure of integers, valid for any bytes; the slice covers
    // exactly it and is not used otherwise while it exists.
    let bytes = unsafe { std::slice::from_raw_parts_mut(std::ptr::from_mut(&mut status).cast::<u8>(), size_of::<SERVICE_STATUS_PROCESS>()) };
    // SAFETY: the handle is open with SERVICE_QUERY_STATUS; `bytes` is writable and as large as the
    // SERVICE_STATUS_PROCESS this level writes; `needed` is a valid place for the size.
    unsafe { QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed) }.map_err(|e| sc_error(&e))?;
    Ok((status.dwCurrentState == SERVICE_RUNNING && status.dwProcessId != 0).then_some(status.dwProcessId))
}

pub fn service_exists(name: &str) -> io::Result<bool> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    match open_service(&manager, name, SERVICE_QUERY_STATUS) {
        Ok(found) => Ok(found.is_some()),
        // It exists, but this account may not look at it.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(true),
        Err(e) => Err(e),
    }
}

/// A security descriptor made from SDDL, freed on drop.
struct LocalDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW
        // (or GetNamedSecurityInfoW) for us and is freed once, here.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

pub fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    set_access_list(path, PRIVATE_DIR_SDDL)
}

/// Replaces the access list of `path` with the DACL of `sddl` (which must have one), protected
/// from the parent's when `sddl` says so (`D:P...`).
fn set_access_list(path: &Path, sddl: &str) -> io::Result<()> {
    let sddl = wide(sddl.as_ref())?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the SDDL is NUL-terminated UTF-16 that outlives the call; `descriptor` is a valid
    // place for the pointer, freed by `LocalDescriptor`.
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut descriptor, None) }
        .map_err(|e| io_error(&e))?;
    let descriptor = LocalDescriptor(descriptor);
    let mut present = windows::core::BOOL::default();
    let mut defaulted = windows::core::BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: the descriptor is valid while `descriptor` lives; the three places are valid. `dacl`
    // points into the descriptor.
    unsafe { GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) }.map_err(|e| io_error(&e))?;
    if !present.as_bool() || dacl.is_null() {
        return Err(io::Error::other("the data directory's access list was not made"));
    }
    let path_wide = wide(path.as_os_str())?;
    // SAFETY: the path is NUL-terminated UTF-16; `dacl` is a valid ACL inside the descriptor, which
    // outlives the call; owner, group and SACL are left as they are.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(path_wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl.cast_const()),
            None,
        )
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(i32::try_from(status.0).unwrap_or(0)));
    }
    Ok(())
}

/// The access list of a file or directory, as the OS holds it (tests).
#[cfg(test)]
pub(crate) fn access_list(path: &Path) -> io::Result<Vec<crate::pipe::AccessEntry>> {
    use windows::Win32::Security::Authorization::GetNamedSecurityInfoW;
    let path_wide = wide(path.as_os_str())?;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the path is NUL-terminated UTF-16; `dacl` and `descriptor` are valid places for the
    // results; the descriptor is freed by `LocalDescriptor` and `dacl` points into it.
    let status = unsafe {
        GetNamedSecurityInfoW(PCWSTR(path_wide.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, &mut descriptor)
    };
    if status.is_err() {
        return Err(io::Error::from_raw_os_error(i32::try_from(status.0).unwrap_or(0)));
    }
    let descriptor = LocalDescriptor(descriptor);
    let entries = crate::windows::pipe::read_dacl(dacl);
    drop(descriptor);
    entries
}

fn netsh_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join(r"System32\netsh.exe")
}

/// Runs `netsh advfirewall firewall <args>`; whether it succeeded.
fn netsh(args: &[OsString]) -> io::Result<bool> {
    let output = std::process::Command::new(netsh_path())
        .args(["advfirewall", "firewall"])
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output()?;
    Ok(output.status.success())
}

fn check_rule_name(name: &str) -> io::Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a firewall rule name of letters, digits, '-', '_' and '.'"));
    }
    Ok(())
}

/// The arguments of `netsh advfirewall firewall add rule` for `rule`.
pub(crate) fn add_rule_args(rule: &FirewallRule) -> Vec<OsString> {
    let protocol = match rule.protocol {
        Protocol::Tcp => "TCP",
        Protocol::Udp => "UDP",
    };
    let mut program = OsString::from("program=");
    program.push(rule.program.as_os_str());
    vec![
        "add".into(),
        "rule".into(),
        format!("name={}", rule.name).into(),
        "dir=in".into(),
        "action=allow".into(),
        format!("protocol={protocol}").into(),
        format!("localport={}", rule.port).into(),
        program,
        if rule.any_network { "profile=any" } else { "profile=private,domain" }.into(),
        "enable=yes".into(),
    ]
}

pub fn add_firewall_rule(rule: &FirewallRule) -> io::Result<()> {
    check_rule_name(&rule.name)?;
    if netsh(&add_rule_args(rule))? {
        Ok(())
    } else {
        Err(io::Error::other(format!("netsh could not add the firewall rule {} (is this prompt elevated?)", rule.name)))
    }
}

pub fn firewall_rule_exists(name: &str) -> io::Result<bool> {
    check_rule_name(name)?;
    netsh(&["show".into(), "rule".into(), format!("name={name}").into()])
}

/// The display driver's directory's access list: full control for `SYSTEM` and the
/// administrators group, read and execute (`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`) for
/// `LOCAL SERVICE` and `NETWORK SERVICE`, protected, inherited by what is made in it.
const SERVICE_READABLE_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;LS)(A;OICI;0x1200a9;;;NS)";

pub fn create_service_readable_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    set_access_list(path, SERVICE_READABLE_DIR_SDDL)
}

fn system32(program: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    root.join("System32").join(program)
}

/// `CREATE_NO_WINDOW`: no console flashes up.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Runs `pnputil` with `args`; whether it succeeded (0, or 3010: done, a restart completes it) and
/// what it printed.
fn pnputil(args: &[OsString]) -> io::Result<(bool, String)> {
    let output = std::process::Command::new(system32("pnputil.exe"))
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output()?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((matches!(output.status.code(), Some(0 | 3010)), text))
}

/// `pnputil`'s output on one line, for an error message.
fn one_line(output: &str) -> String {
    output.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" / ")
}

pub fn add_driver_package(inf: &Path) -> io::Result<String> {
    let (ok, output) = pnputil(&["/add-driver".into(), inf.as_os_str().to_owned(), "/install".into()])?;
    if !ok {
        return Err(io::Error::other(format!("pnputil refused the driver package {}: {}", inf.display(), one_line(&output))));
    }
    if let Some(name) = crate::install::parse_published_name(&output) {
        return Ok(name);
    }
    // Not in the output: found by the package's original name.
    let original = inf.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match driver_packages(&original)?.as_slice() {
        [name] => Ok(name.clone()),
        _ => Err(io::Error::other(format!("pnputil added {} but its published name could not be told: {}", inf.display(), one_line(&output)))),
    }
}

pub fn driver_packages(original_name: &str) -> io::Result<Vec<String>> {
    let (ok, output) = pnputil(&["/enum-drivers".into()])?;
    if !ok {
        return Err(io::Error::other(format!("pnputil could not list the driver store: {}", one_line(&output))));
    }
    Ok(crate::install::parse_driver_packages(&output, original_name))
}

pub fn remove_devices(instance_prefix: &str) -> io::Result<Vec<String>> {
    let (ok, output) = pnputil(&["/enum-devices".into()])?;
    if !ok {
        return Err(io::Error::other(format!("pnputil could not list the devices: {}", one_line(&output))));
    }
    let mut removed = Vec::new();
    for id in crate::install::parse_device_ids(&output, instance_prefix) {
        let (ok, output) = pnputil(&["/remove-device".into(), id.clone().into()])?;
        if !ok {
            return Err(io::Error::other(format!("pnputil could not remove the device {id}: {}", one_line(&output))));
        }
        removed.push(id);
    }
    Ok(removed)
}

pub fn delete_driver_package(published_name: &str) -> io::Result<()> {
    let (ok, output) = pnputil(&["/delete-driver".into(), published_name.into(), "/uninstall".into(), "/force".into()])?;
    if ok { Ok(()) } else { Err(io::Error::other(format!("pnputil could not remove the driver package {published_name}: {}", one_line(&output)))) }
}

pub fn restart_service_forced(name: &str) -> io::Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a service name of letters, digits, '-' and '_'"));
    }
    let output = std::process::Command::new(system32(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", &format!("Restart-Service -Name '{name}' -Force -ErrorAction Stop")])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("could not restart the service {name}: {}", one_line(&String::from_utf8_lossy(&output.stderr)))))
    }
}

pub fn remove_firewall_rule(name: &str) -> io::Result<bool> {
    if !firewall_rule_exists(name)? {
        return Ok(false);
    }
    if netsh(&["delete".into(), "rule".into(), format!("name={name}").into()])? {
        Ok(true)
    } else {
        Err(io::Error::other(format!("netsh could not remove the firewall rule {name} (is this prompt elevated?)")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipe::PipeAccess;
    use crate::session::Sid;

    #[test]
    fn a_service_that_does_not_exist_is_reported_absent_and_not_deleted() {
        let name = format!("rmstsc-no-such-service-{}", std::process::id());
        assert!(!service_exists(&name).expect("asked the service manager"));
        // Opening a service that is not there fails before anything could be stopped or removed.
        assert!(!delete_service(&name, Duration::ZERO).expect("asked the service manager"));
        assert!(service_exists("EventLog").expect("asked the service manager"), "Windows' own event log service exists");
    }

    #[test]
    fn the_private_directory_admits_the_system_and_administrators_only() {
        let dir = std::env::temp_dir().join(format!("rmstsc-private-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_private_dir(&dir.join("inner")).expect("made");
        let entries = access_list(&dir.join("inner")).expect("read back");
        let system = Sid::local_system();
        // S-1-5-32-544, BUILTIN\Administrators.
        let administrators = Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]).expect("well formed");
        let sids: Vec<&Sid> = entries.iter().map(|e| &e.sid).collect();
        assert_eq!(sids, vec![&system, &administrators], "exactly SYSTEM and Administrators: {entries:?}");
        assert!(entries.iter().all(|e| e.access == PipeAccess::Full), "full control each: {entries:?}");
        // This account is the owner, so it may still read and change the list: it gives itself
        // the directory back to remove it.
        set_access_list(&dir.join("inner"), &format!("D:P(A;OICI;FA;;;{})", Sid::current_user().expect("this account"))).expect("given back");
        std::fs::remove_dir(dir.join("inner")).expect("removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_display_drivers_directory_is_readable_by_the_service_accounts() {
        let dir = std::env::temp_dir().join(format!("rmstsc-readable-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_service_readable_dir(&dir.join("inner")).expect("made");
        let entries = access_list(&dir.join("inner")).expect("read back");
        let administrators = Sid::from_bytes(vec![1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]).expect("well formed");
        // S-1-5-19 and S-1-5-20.
        let local_service = Sid::from_bytes(vec![1, 1, 0, 0, 0, 0, 0, 5, 19, 0, 0, 0]).expect("well formed");
        let network_service = Sid::from_bytes(vec![1, 1, 0, 0, 0, 0, 0, 5, 20, 0, 0, 0]).expect("well formed");
        let got: Vec<(&Sid, &PipeAccess)> = entries.iter().map(|e| (&e.sid, &e.access)).collect();
        let read_execute = PipeAccess::Other(0x0012_00a9);
        assert_eq!(
            got,
            vec![
                (&Sid::local_system(), &PipeAccess::Full),
                (&administrators, &PipeAccess::Full),
                (&local_service, &read_execute),
                (&network_service, &read_execute),
            ]
        );
        set_access_list(&dir.join("inner"), &format!("D:P(A;OICI;FA;;;{})", Sid::current_user().expect("this account"))).expect("given back");
        std::fs::remove_dir(dir.join("inner")).expect("removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_service_name_that_is_not_one_is_not_restarted() {
        for name in ["", "Term Service", "x'; Stop-Computer; '"] {
            assert_eq!(restart_service_forced(name).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput), "{name}");
        }
    }

    #[test]
    fn firewall_rules_are_named_for_one_program_and_port() {
        let rule = FirewallRule {
            name: "rmstsc-server-TCP-In".into(),
            program: PathBuf::from(r"C:\Program Files\rmstsc\rmstsc-server.exe"),
            protocol: Protocol::Tcp,
            port: 3391,
            any_network: false,
        };
        let args: Vec<String> = add_rule_args(&rule).into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "add", "rule", "name=rmstsc-server-TCP-In", "dir=in", "action=allow", "protocol=TCP", "localport=3391",
                r"program=C:\Program Files\rmstsc\rmstsc-server.exe", "profile=private,domain", "enable=yes",
            ]
        );
        let udp = FirewallRule { protocol: Protocol::Udp, any_network: true, ..rule };
        let args = add_rule_args(&udp);
        assert!(args.contains(&OsString::from("protocol=UDP")) && args.contains(&OsString::from("profile=any")));
        assert!(check_rule_name("two words").is_err() && check_rule_name("x\"y").is_err() && check_rule_name("").is_err());
        assert_eq!(add_firewall_rule(&FirewallRule { name: "bad name".into(), ..udp }).err().map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
    }
}

/// Tests that need an elevated administrator and change the machine: `just system-test` runs
/// them on `nuck10` as SYSTEM. Ignored under `just test`.
#[cfg(test)]
mod system_tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::windows::service::service_helper::{MAGIC, REQUEST_FILE, TEST_NAME};

    /// Registers the test binary's service helper as a service, starts it, sees it run, stops and
    /// removes it, and checks that nothing of it is left in the service manager.
    #[test]
    #[ignore = "installs and removes a temporary service: run by `just system-test` on nuck10"]
    fn a_service_installed_for_the_test_runs_stops_and_is_removed() {
        let name = format!("rmstsc-systemtest-{}", std::process::id());
        let exe = std::env::current_exe().expect("the test binary");
        let dir = exe.parent().expect("a folder").to_path_buf();
        for file in ["service-running", "service-stopped"] {
            let _ = std::fs::remove_file(dir.join(file));
        }
        std::fs::write(dir.join(REQUEST_FILE), format!("{MAGIC}\n{name}\n")).expect("request");
        let spec = ServiceSpec {
            name: name.clone(),
            display_name: format!("rmstsc system test {name}"),
            description: "Made and removed by rmstsc-platform's system test.".into(),
            program: exe.clone(),
            args: ["--exact", TEST_NAME, "--ignored", "--test-threads=1"].map(OsString::from).to_vec(),
        };
        assert!(!service_exists(&name).expect("asked"));
        create_service(&spec).expect("registered");
        let outcome = std::panic::catch_unwind(|| {
            assert_eq!(create_service(&spec).err().map(|e| e.kind()), Some(io::ErrorKind::AlreadyExists), "not twice");
            start_service(&name).expect("started");
            let started = Instant::now();
            while !dir.join("service-running").exists() {
                assert!(started.elapsed() < Duration::from_secs(30), "the service did not report running");
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let deleted = delete_service(&name, Duration::from_secs(30));
        let _ = std::fs::remove_file(dir.join(REQUEST_FILE));
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        assert!(deleted.expect("stopped and removed"), "it was there to remove");
        assert!(dir.join("service-stopped").exists(), "the service saw the stop request");
        assert!(!service_exists(&name).expect("asked"), "nothing left in the service manager");
        for file in ["service-running", "service-stopped"] {
            let _ = std::fs::remove_file(dir.join(file));
        }
    }
}
