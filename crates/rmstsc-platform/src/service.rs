//! Running as a service of the OS's service manager, for the server's service (plan 6): the
//! process hands itself to the service manager, which calls the service's main function on a
//! thread of its own and sends it controls (stop, shutdown, session changes); the main function
//! reports its state (running, stopping) and the service is reported stopped when it returns.
//! Windows: the service control dispatcher (`StartServiceCtrlDispatcherW`), a control handler
//! (`RegisterServiceCtrlHandlerExW`) and `SetServiceStatus`. Every other OS: `Unsupported`.
//!
//! Registering the service with the service manager is in [`crate::install`].

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use crate::session::SessionChange;

/// What the service manager asks of a running service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceControl {
    /// Stop (from `sc stop`, the Services console, an uninstall).
    Stop,
    /// The system shuts down: stop, within the shorter time the system allows.
    Shutdown,
    /// A session changed (logon, logoff, console connect, ...).
    SessionChange(SessionChange),
}

/// What a control code from the service manager means for the service (pure, so it is tested on
/// every OS): a control to hand on, a question the handler answers itself, or one it does not
/// take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows handler calls `control_from_raw`
pub(crate) enum Handled {
    Control(ServiceControl),
    /// `SERVICE_CONTROL_INTERROGATE`: answered with "no error"; the service manager keeps the
    /// status last reported.
    Interrogate,
    NotImplemented,
}

/// Windows' control codes: `SERVICE_CONTROL_STOP` (1), `_INTERROGATE` (4), `_SHUTDOWN` (5),
/// `_SESSIONCHANGE` (14, with the `WTS_*` event and the session from its event data).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn control_from_raw(control: u32, event_type: u32, session: Option<u32>) -> Handled {
    match control {
        1 => Handled::Control(ServiceControl::Stop),
        4 => Handled::Interrogate,
        5 => Handled::Control(ServiceControl::Shutdown),
        14 => match session.and_then(|session| SessionChange::from_raw(event_type, session)) {
            Some(change) => Handled::Control(ServiceControl::SessionChange(change)),
            // A session change the handler cannot read is still taken (the service re-reads the
            // sessions on its own), just not handed on.
            None => Handled::Interrogate,
        },
        _ => Handled::NotImplemented,
    }
}

/// What the service's main function gets: the controls the service manager sends, and a way to
/// report the service's state.
pub struct ServiceContext {
    controls: mpsc::Receiver<ServiceControl>,
    #[cfg(windows)]
    status: crate::windows::service::Status,
}

impl ServiceContext {
    /// The next control, waiting at most `timeout`; `Ok(None)` when none came. An error means the
    /// service manager's handler is gone and no control will come any more.
    pub fn recv_timeout(&self, timeout: Duration) -> io::Result<Option<ServiceControl>> {
        match self.controls.recv_timeout(timeout) {
            Ok(control) => Ok(Some(control)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("the service control handler is gone")),
        }
    }

    /// The service has started: it runs, and takes stop, shutdown and session changes.
    pub fn report_running(&self) {
        #[cfg(windows)]
        self.status.running();
    }

    /// The service is stopping and expects to be done within `wait_hint` (reported again by
    /// each call, which also counts as progress).
    pub fn report_stopping(&self, wait_hint: Duration) {
        #[cfg(windows)]
        self.status.stopping(wait_hint);
        #[cfg(not(windows))]
        let _ = wait_hint;
    }
}

/// The service's main function: called once, on a thread the service manager starts, with the
/// service reported as starting; when it returns, the service is reported stopped (exit code 0
/// for `Ok`; for an error, a service-specific error, so the service manager's restart-on-failure
/// applies when the service is configured for it). A panic counts as an error.
pub type ServiceMain = Box<dyn FnOnce(ServiceContext) -> anyhow::Result<()> + Send + 'static>;

/// Hands this process to the service manager as the service `name` and returns once the service
/// has stopped. `NotConnected` when the process was not started by the service manager (started
/// by hand, from a console); `Unsupported` on every OS but Windows. Once per process.
pub fn run_service(name: &str, main: ServiceMain) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::service::run(name, main)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, main);
        Err(io::Error::new(io::ErrorKind::Unsupported, "services are supported on Windows only"))
    }
}

/// The process the service manager names as the running service `name`'s (Windows:
/// `QueryServiceStatusEx`; for a service in a shared host process, that host process). `Ok(None)`
/// while the service does not run; `NotFound` when there is no such service. Any account may ask.
/// For the server's control pipe (plan 6): only the process of Windows' Remote Desktop service
/// (`TermService`), which loads the protocol provider, is answered. `Unsupported` on every OS but
/// Windows.
pub fn service_process_id(name: &str) -> io::Result<Option<u32>> {
    #[cfg(windows)]
    {
        crate::windows::install::service_process_id(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(io::Error::new(io::ErrorKind::Unsupported, "services are supported on Windows only"))
    }
}

#[cfg(windows)]
impl ServiceContext {
    pub(crate) fn new(controls: mpsc::Receiver<ServiceControl>, status: crate::windows::service::Status) -> Self {
        Self { controls, status }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionEvent;

    #[test]
    fn control_codes_are_read_as_windows_numbers_them() {
        assert_eq!(control_from_raw(1, 0, None), Handled::Control(ServiceControl::Stop));
        assert_eq!(control_from_raw(5, 0, None), Handled::Control(ServiceControl::Shutdown));
        assert_eq!(control_from_raw(4, 0, None), Handled::Interrogate);
        let logon = SessionChange { event: SessionEvent::Logon, session: 3 };
        assert_eq!(control_from_raw(14, 5, Some(3)), Handled::Control(ServiceControl::SessionChange(logon)));
        assert_eq!(control_from_raw(14, 99, Some(3)), Handled::Interrogate, "an unknown session event is taken, not handed on");
        assert_eq!(control_from_raw(14, 5, None), Handled::Interrogate, "no event data");
        // Pause, continue, parameter change, power events: not taken.
        for code in [2, 3, 6, 13, 15] {
            assert_eq!(control_from_raw(code, 0, None), Handled::NotImplemented, "{code}");
        }
    }

    /// RPCSS runs on every Windows machine from boot to shutdown; no service has this name.
    #[test]
    fn the_service_manager_names_a_running_services_process() {
        if cfg!(windows) {
            let rpc = service_process_id("RpcSs").expect("asked").expect("RPCSS runs");
            assert!(rpc != 0 && rpc != std::process::id(), "{rpc}");
            assert_eq!(service_process_id("RpcSs").expect("again"), Some(rpc), "the same process twice");
            let missing = service_process_id("rmstsc-no-such-service").err().map(|e| e.kind());
            assert_eq!(missing, Some(io::ErrorKind::NotFound));
            // Printed only: whether Windows' Remote Desktop service runs on this machine.
            println!("TermService: {:?}", service_process_id("TermService"));
        } else {
            assert_eq!(service_process_id("TermService").err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
        }
    }

    #[test]
    fn a_process_not_started_by_the_service_manager_is_told_so() {
        let error = run_service("rmstsc-not-a-service", Box::new(|_| Ok(()))).expect_err("not under the service manager");
        if cfg!(windows) {
            assert_eq!(error.kind(), io::ErrorKind::NotConnected, "{error}");
        } else {
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }
}
