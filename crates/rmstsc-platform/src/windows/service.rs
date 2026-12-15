//! The service control dispatcher on Windows, for `crate::service`.
//!
//! `StartServiceCtrlDispatcherW` takes over the calling thread until the service has stopped and
//! calls the service's main function (`service_main` below) on a thread of the service manager's.
//! That function has no context argument, so the Rust main function waits for it in a static.
//! The control handler (`handler`) runs on the dispatcher's thread and only hands controls on
//! through a channel, so it never blocks the service manager.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR};
use windows::Win32::System::RemoteDesktop::WTSSESSION_NOTIFICATION;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_SESSIONCHANGE,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::service::{Handled, ServiceContext, ServiceControl, ServiceMain, control_from_raw};
use crate::windows::session::{io_error, is_win32, wide};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The main function and the service's name, from `run` until `service_main` takes them.
struct Pending {
    name: Vec<u16>,
    main: ServiceMain,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
/// Where the control handler sends controls, while the main function runs.
static CONTROLS: Mutex<Option<mpsc::Sender<ServiceControl>>> = Mutex::new(None);

pub fn run(name: &str, main: ServiceMain) -> io::Result<()> {
    let mut table_name = wide(name.as_ref())?;
    *lock(&PENDING) = Some(Pending { name: table_name.clone(), main });
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(table_name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry, as the call requires; the name is NUL-terminated
    // UTF-16 and, like the table, outlives the call, which returns only once the service stopped.
    let result = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    lock(&PENDING).take();
    match result {
        Ok(()) => Ok(()),
        Err(e) if is_win32(&e, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => {
            Err(io::Error::new(io::ErrorKind::NotConnected, "this process was not started by the service manager"))
        }
        Err(e) => Err(io_error(&e)),
    }
}

/// The service's main function, called by the dispatcher on a thread of its own.
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(Pending { name, main }) = lock(&PENDING).take() else { return };
    let (controls_tx, controls) = mpsc::channel();
    *lock(&CONTROLS) = Some(controls_tx);
    // SAFETY: the name is NUL-terminated UTF-16 that outlives the call; the handler is a function
    // that lives for the whole program and uses no context.
    let handle = match unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(handler), None) } {
        Ok(handle) => handle,
        Err(_) => {
            lock(&CONTROLS).take();
            return;
        }
    };
    let status = Status::new(handle);
    status.set(SERVICE_START_PENDING, 0, Duration::from_secs(30), NO_ERROR.0, 0);
    let context = ServiceContext::new(controls, status.clone());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || main(context)));
    lock(&CONTROLS).take();
    match result {
        Ok(Ok(())) => status.set(SERVICE_STOPPED, 0, Duration::ZERO, NO_ERROR.0, 0),
        Ok(Err(_)) | Err(_) => status.set(SERVICE_STOPPED, 0, Duration::ZERO, ERROR_SERVICE_SPECIFIC_ERROR.0, 1),
    }
}

/// The control handler, called by the dispatcher on its own thread.
unsafe extern "system" fn handler(control: u32, event_type: u32, event_data: *mut core::ffi::c_void, _context: *mut core::ffi::c_void) -> u32 {
    let session = if control == SERVICE_CONTROL_SESSIONCHANGE && !event_data.is_null() {
        // SAFETY: with SERVICE_CONTROL_SESSIONCHANGE the event data is a WTSSESSION_NOTIFICATION,
        // valid for the duration of the call (documented); it is copied out at once.
        Some(unsafe { event_data.cast::<WTSSESSION_NOTIFICATION>().read_unaligned() }.dwSessionId)
    } else {
        None
    };
    match control_from_raw(control, event_type, session) {
        Handled::Control(control) => {
            if let Some(controls) = lock(&CONTROLS).as_ref() {
                let _ = controls.send(control);
            }
            NO_ERROR.0
        }
        Handled::Interrogate => NO_ERROR.0,
        Handled::NotImplemented => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// The handle the service reports its status with.
#[derive(Clone)]
pub struct Status {
    inner: Arc<StatusInner>,
}

struct StatusInner {
    handle: SERVICE_STATUS_HANDLE,
    checkpoint: AtomicU32,
}

// SAFETY: a service status handle is a token the service manager hands out, which SetServiceStatus
// accepts from any thread of the process (documented); it is never closed.
unsafe impl Send for StatusInner {}
// SAFETY: as above; the handle is only read, the checkpoint is atomic.
unsafe impl Sync for StatusInner {}

impl Status {
    fn new(handle: SERVICE_STATUS_HANDLE) -> Self {
        Self { inner: Arc::new(StatusInner { handle, checkpoint: AtomicU32::new(0) }) }
    }

    fn set(&self, state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, wait_hint: Duration, exit_code: u32, specific: u32) {
        let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: specific,
            dwCheckPoint: if pending { self.inner.checkpoint.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 },
            dwWaitHint: u32::try_from(wait_hint.as_millis()).unwrap_or(u32::MAX),
        };
        // SAFETY: the handle came from RegisterServiceCtrlHandlerExW and is valid for the life of
        // the service; `status` is a valid SERVICE_STATUS that outlives the call.
        let _ = unsafe { SetServiceStatus(self.inner.handle, &status) };
    }

    pub fn running(&self) {
        self.set(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE, Duration::ZERO, NO_ERROR.0, 0);
    }

    pub fn stopping(&self, wait_hint: Duration) {
        self.set(SERVICE_STOP_PENDING, 0, wait_hint, NO_ERROR.0, 0);
    }
}

/// The test binary's helper mode that a SYSTEM test installs as a service: it reports running,
/// writes what it saw into files beside the binary and stops when told to. It acts only when its
/// folder holds the request file the test writes, so running it by hand does nothing.
#[cfg(test)]
pub(crate) mod service_helper {
    use std::time::{Duration, Instant};

    use crate::service::{ServiceControl, run_service};

    pub(crate) const TEST_NAME: &str = "windows::service::service_helper::service_helper_runs_as_a_service";
    pub(crate) const REQUEST_FILE: &str = "rmstsc-service-helper.request";
    pub(crate) const MAGIC: &str = "rmstsc-service-helper 1";

    #[test]
    #[ignore = "helper mode of the service test: the service manager starts it; without the test's request file beside the binary it does nothing"]
    fn service_helper_runs_as_a_service() {
        let exe = std::env::current_exe().expect("the test binary");
        let dir = exe.parent().expect("a folder").to_path_buf();
        let Ok(request) = std::fs::read_to_string(dir.join(REQUEST_FILE)) else { return };
        let mut lines = request.lines();
        if lines.next() != Some(MAGIC) {
            return;
        }
        let name = lines.next().expect("the service's name").to_owned();
        let result = run_service(
            &name,
            Box::new(move |context| {
                context.report_running();
                std::fs::write(dir.join("service-running"), "running")?;
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(120) {
                    match context.recv_timeout(Duration::from_millis(200))? {
                        Some(ServiceControl::Stop | ServiceControl::Shutdown) => {
                            context.report_stopping(Duration::from_secs(5));
                            std::fs::write(dir.join("service-stopped"), "stopped")?;
                            return Ok(());
                        }
                        Some(ServiceControl::SessionChange(_)) | None => {}
                    }
                }
                anyhow::bail!("no stop request within two minutes")
            }),
        );
        result.expect("ran as a service");
    }
}
