//! The control pipe's server, over any byte stream: what IronRDP's protocol provider, loaded by
//! Windows' Remote Desktop service (TermService), asks the service, and the answers. The
//! messages, their framing and the protocol version are the fork's `ironrdp-wtsprotocol-ipc`.
//!
//! Each command arrives on its own connection, as one frame, and gets one answer. The provider
//! writes its command before it reads, so the command is read first; then, in this order:
//!
//! 1. **Who is calling.** Every command is refused (an `Error` answer, nothing done) unless the
//!    calling process is the one the service manager names as TermService's. The pipe's access
//!    list already admits only SYSTEM and NetworkService; this check keeps other services that
//!    run as NetworkService out.
//! 2. **The protocol version.** A command of another version, or of none, is refused with an
//!    `Error` that says so; the provider logs it.
//! 3. **The command**, as gate 2 recorded them (see [`ControlServer::handle`]).
//!
//! The provider polls: for new connections every 350 ms, for the client's data about 25 times per
//! connection, for the credentials every 250 ms until they are there. None of that is logged per
//! call; what changes is (a connection taken, credentials handed over, a session named, a
//! connection closed), once. Answers that carry credentials are wiped after they are written,
//! with the buffer they were written from. Nothing logged names a user, a domain or a password.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironrdp_wtsprotocol_ipc::display::DisplaySize;
use ironrdp_wtsprotocol_ipc::{DEFAULT_MAX_FRAME_SIZE, ProviderCommand, RemoteAppSettings, ServiceEvent};
use tracing::{info, warn};
use zeroize::{Zeroize as _, Zeroizing};

use super::handoff::{ClientData, Closed, Fetch, Handoff, ProviderEvent};
use crate::link::Streams;

/// The service whose process alone may use the control pipe.
pub const TERMSERVICE: &str = "TermService";
/// The longest the service holds a poll for new connections open, whatever the provider asks
/// (it asks for 250 ms and gives up on an answer after its wait plus 5 s).
pub const LONGEST_POLL: Duration = Duration::from_secs(2);

/// Which process is TermService's, as the service manager says (the platform's in the service,
/// a fake in tests).
pub trait TermServiceProcess: Send + Sync + 'static {
    /// `Ok(None)` while TermService does not run.
    fn process_id(&self) -> io::Result<Option<u32>>;
}

/// What the service does when the provider changes something (`super::WindowsSessions`). Called
/// on the command's own thread, after its answer was written.
pub trait ControlEvents: Send + Sync + 'static {
    /// The provider named another session for connection `connection`; `current`: the one the
    /// client is on.
    fn session_bound(&self, connection: u32, session: u32, current: bool);
    /// The provider closed connection `connection`; what it ended.
    fn connection_closed(&self, connection: u32, closed: Closed);
    /// The provider stopped its listener (TermService stops, or the listener was turned off): the
    /// connections it knew of are gone.
    fn provider_stopped(&self);
}

/// What to do after the answer was written.
enum Follow {
    Bound { connection: u32, session: u32, current: bool },
    Closed { connection: u32, closed: Closed },
    Stopped,
}

/// Serves the control pipe's commands from the logons in a [`Handoff`].
pub struct ControlServer {
    handoff: Arc<Handoff>,
    termservice: Arc<dyn TermServiceProcess>,
    events: Arc<dyn ControlEvents>,
    /// Where the display driver reads each session's size (`None`: not published).
    display_dir: Option<PathBuf>,
    /// The port the service listens on, to say so when the provider's listener names another.
    port: Option<u16>,
    /// What was logged once.
    noted: Mutex<HashSet<String>>,
    /// The process of TermService that last talked to the pipe, while it is the one the service
    /// manager names.
    provider: Mutex<Option<u32>>,
}

impl ControlServer {
    pub fn new(
        handoff: Arc<Handoff>,
        termservice: Arc<dyn TermServiceProcess>,
        events: Arc<dyn ControlEvents>,
        display_dir: Option<PathBuf>,
        port: Option<u16>,
    ) -> Self {
        Self { handoff, termservice, events, display_dir, port, noted: Mutex::new(HashSet::new()), provider: Mutex::new(None) }
    }

    /// Whether `what` is logged for the first time.
    fn first(&self, what: String) -> bool {
        self.noted.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(what)
    }

    /// Serves one connection of the pipe: one command, one answer. `caller` is the process that
    /// opened it, as the pipe says.
    pub fn serve(&self, streams: Streams, caller: io::Result<u32>) -> io::Result<()> {
        let Streams { mut reader, mut writer } = streams;
        // Read first: the provider writes its command before it reads. Wiped after decoding.
        let payload = Zeroizing::new(ironrdp_wtsprotocol_ipc::read_frame(&mut reader, DEFAULT_MAX_FRAME_SIZE)?);
        if let Err(refusal) = self.check_caller(caller) {
            return reply(&mut writer, ServiceEvent::Error { message: refusal });
        }
        let command: ProviderCommand = match ironrdp_wtsprotocol_ipc::decode_control_message(&payload) {
            Ok(command) => command,
            Err(error) if ironrdp_wtsprotocol_ipc::is_protocol_version_mismatch(&error) => {
                let message = error.to_string();
                if self.first(format!("version {message}")) {
                    warn!(%message, "refused a provider of another control protocol version");
                }
                return reply(&mut writer, ServiceEvent::Error { message });
            }
            Err(_) => {
                if self.first("malformed".into()) {
                    warn!("refused a malformed control command");
                }
                return reply(&mut writer, ServiceEvent::Error { message: "malformed control command".into() });
            }
        };
        let (answer, follow) = self.handle(command);
        reply(&mut writer, answer)?;
        match follow {
            Some(Follow::Bound { connection, session, current }) => self.events.session_bound(connection, session, current),
            Some(Follow::Closed { connection, closed }) => self.events.connection_closed(connection, closed),
            Some(Follow::Stopped) => self.events.provider_stopped(),
            None => {}
        }
        Ok(())
    }

    /// Whether `caller` is TermService's process; the reason for the refusal if not. The service
    /// manager is asked for every command (a cheap local question), so a process id that
    /// TermService no longer has never counts.
    fn check_caller(&self, caller: io::Result<u32>) -> Result<(), String> {
        let caller = caller.map_err(|error| {
            if self.first("no caller".into()) {
                warn!(%error, "refused a control command: the pipe cannot name the calling process");
            }
            "refused: the calling process is not known".to_owned()
        })?;
        let termservice = match self.termservice.process_id() {
            Ok(process) => process,
            Err(error) => {
                if self.first("termservice unknown".into()) {
                    warn!(%error, "cannot ask the service manager which process is Windows' Remote Desktop service");
                }
                None
            }
        };
        if termservice == Some(caller) {
            *self.provider.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(caller);
            return Ok(());
        }
        if self.first(format!("caller {caller}")) {
            warn!(process = caller, "refused a control command from a process that is not Windows' Remote Desktop service");
        }
        Err("refused: only Windows' Remote Desktop service may use this pipe".into())
    }

    /// Whether the TermService process that talked to the pipe last is gone (stopped, or another
    /// process since a restart), as the service manager says now. Once.
    pub fn provider_changed(&self) -> bool {
        let mut provider = self.provider.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(last) = *provider else { return false };
        match self.termservice.process_id() {
            Ok(now) if now != Some(last) => {
                *provider = None;
                true
            }
            _ => false,
        }
    }

    /// The answer to one command from TermService's provider.
    fn handle(&self, command: ProviderCommand) -> (ServiceEvent, Option<Follow>) {
        match command {
            ProviderCommand::StartListen { listener_name, port } => {
                if self.first(format!("listen {listener_name}")) {
                    info!(listener = %listener_name, "Windows' Remote Desktop service started our listener");
                }
                if let (Some(theirs), Some(ours)) = (port, self.port)
                    && theirs != ours
                    && self.first(format!("port {theirs}"))
                {
                    warn!(listener = %listener_name, registered = theirs, listening = ours, "the listener is registered with another port than the service listens on");
                }
                (ServiceEvent::ListenerStarted { listener_name }, None)
            }
            ProviderCommand::StopListen { listener_name } => {
                self.noted.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&format!("listen {listener_name}"));
                info!(listener = %listener_name, "Windows' Remote Desktop service stopped our listener");
                *self.provider.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                (ServiceEvent::ListenerStopped { listener_name }, Some(Follow::Stopped))
            }
            ProviderCommand::WaitForIncoming { listener_name, timeout_ms, .. } => {
                let wait = Duration::from_millis(u64::from(timeout_ms)).min(LONGEST_POLL);
                match self.handoff.next_event(wait) {
                    Some(ProviderEvent::Incoming { connection }) => {
                        info!(connection, "Windows' Remote Desktop service took the logon");
                        (ServiceEvent::IncomingConnection { listener_name, connection_id: connection, peer_addr: None }, None)
                    }
                    Some(ProviderEvent::Broken { connection, reason }) => {
                        info!(connection, %reason, "told Windows' Remote Desktop service that the connection broke");
                        (ServiceEvent::ConnectionBroken { connection_id: connection, reason }, None)
                    }
                    None => (ServiceEvent::NoIncoming, None),
                }
            }
            ProviderCommand::AcceptConnection { connection_id } => {
                if self.handoff.accept(connection_id) {
                    (ServiceEvent::ConnectionReady { connection_id }, None)
                } else {
                    (unknown(connection_id), None)
                }
            }
            ProviderCommand::CloseConnection { connection_id } => match self.handoff.close(connection_id) {
                Some(closed) => (ServiceEvent::Ack, Some(Follow::Closed { connection: connection_id, closed })),
                None => (ServiceEvent::Ack, None),
            },
            ProviderCommand::GetConnectionCredentials { connection_id } => match self.handoff.take_credentials(connection_id) {
                Fetch::Credentials(credentials) => {
                    info!(connection = connection_id, "handed the delegated credentials to Windows' Remote Desktop service");
                    let answer = ServiceEvent::ConnectionCredentials {
                        connection_id,
                        username: credentials.username().to_owned(),
                        domain: credentials.domain().to_owned(),
                        password: credentials.password().to_owned(),
                    };
                    (answer, None)
                }
                Fetch::AlreadyGiven => (ServiceEvent::NoCredentials { connection_id }, None),
                Fetch::Gone => (ServiceEvent::ConnectionBroken { connection_id, reason: "the connection is closed".into() }, None),
            },
            ProviderCommand::GetRemoteAppSettings { connection_id } => match self.handoff.client_data(connection_id) {
                Some(data) => (ServiceEvent::RemoteAppSettings { connection_id, settings: data.map(|d| settings(&d)) }, None),
                None => (unknown(connection_id), None),
            },
            ProviderCommand::SetCaptureSessionId { connection_id, session_id } => {
                if session_id == 0 {
                    return (ServiceEvent::Error { message: "session 0 cannot be served".into() }, None);
                }
                match self.handoff.bind(connection_id, session_id) {
                    Some(binding) if binding.changed => {
                        info!(connection = connection_id, session = session_id, current = binding.current, "Windows named the connection's session");
                        if let Some(data) = &binding.client_data {
                            self.publish_size(data, connection_id, session_id);
                        }
                        (ServiceEvent::Ack, Some(Follow::Bound { connection: connection_id, session: session_id, current: binding.current }))
                    }
                    Some(_) => (ServiceEvent::Ack, None),
                    None => (unknown(connection_id), None),
                }
            }
            ProviderCommand::NotifyIddDriverLoaded { session_id } => {
                if self.first(format!("display {session_id}")) {
                    info!(session = session_id, "the display driver was loaded for the session");
                }
                (ServiceEvent::Ack, None)
            }
            ProviderCommand::OpenVirtualChannel { endpoint_name, .. } => {
                if self.first(format!("channel {endpoint_name}")) {
                    info!(channel = %endpoint_name, "refused a channel Windows asked for (channels through Windows are not served yet)");
                }
                (ServiceEvent::Error { message: "channels are not served".into() }, None)
            }
        }
    }

    /// Writes the size the client asked for where the display driver of session `session` reads it
    /// (the file is replaced whole, so the driver never reads half of it). Only into a directory
    /// that exists: it is made, with its access list, by the driver's install.
    pub fn publish_size(&self, data: &ClientData, connection: u32, session: u32) {
        let Some(dir) = &self.display_dir else { return };
        let Some(size) = display_size(data) else {
            if self.first(format!("size {}x{}", data.desktop_width, data.desktop_height)) {
                info!(width = data.desktop_width, height = data.desktop_height, "the display driver does not take the client's size; the session keeps the driver's own");
            }
            return;
        };
        if !dir.is_dir() {
            if self.first("no display directory".into()) {
                warn!(directory = %dir.display(), "the display driver's directory is missing (the driver's install makes it); the session keeps the driver's own size");
            }
            return;
        }
        match size.publish(dir, session, connection) {
            Ok(()) => info!(session, width = size.width(), height = size.height(), "asked the display driver for the client's size"),
            Err(error) => warn!(session, %error, "cannot write the display's size for the driver"),
        }
    }
}

fn unknown(connection: u32) -> ServiceEvent {
    ServiceEvent::Error { message: format!("connection {connection} is not known") }
}

/// The client's data as the provider takes it. RemoteApp is not offered.
fn settings(data: &ClientData) -> RemoteAppSettings {
    RemoteAppSettings {
        enabled: false,
        client_rail_support_level: None,
        window_capability_set: None,
        client_info_flags: data.flags,
        performance_flags: data.performance_flags,
        keyboard_layout: data.keyboard_layout,
        keyboard_type: data.keyboard_type,
        keyboard_subtype: data.keyboard_subtype,
        keyboard_function_key: data.keyboard_function_keys,
        ime_file_name: data.ime_file_name.clone(),
        desktop_width: data.desktop_width,
        desktop_height: data.desktop_height,
    }
}

/// Writes `answer` as one frame, then wipes it and the buffer it was written from (an answer may
/// carry credentials).
fn reply(writer: &mut dyn io::Write, mut answer: ServiceEvent) -> io::Result<()> {
    let written = ironrdp_wtsprotocol_ipc::encode_control_message(&answer).and_then(|frame| {
        let mut writer = writer;
        ironrdp_wtsprotocol_ipc::write_frame(&mut writer, &frame)?;
        io::Write::flush(&mut writer)
    });
    if let ServiceEvent::ConnectionCredentials { username, domain, password, .. } = &mut answer {
        username.zeroize();
        domain.zeroize();
        password.zeroize();
    }
    written
}

/// The size the display driver can show nearest to `data`'s: an even width, and `None` for a
/// size it does not take at all.
pub fn display_size(data: &ClientData) -> Option<DisplaySize> {
    DisplaySize::new(data.desktop_width & !1, data.desktop_height).ok()
}
