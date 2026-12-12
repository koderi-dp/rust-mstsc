//! The clipboard channel (MS-RDPECLIP) on the server side (plan 5 task 5): this machine's
//! clipboard shared with the client, both ways.
//!
//! IronRDP's `CliprdrServer` runs the protocol, including file streams and their locks, and drives
//! its timeouts; the platform's clipboard (Windows: IronRDP's `WinClipboard`, text, images and
//! files) is the backend. This module adds the lifetime: [`ClipboardFactory`] starts sharing the
//! machine's clipboard through [`ClipboardAccess`] when a connection's clipboard channel is built,
//! which IronRDP does only for a client that has authenticated, and the share stops when that
//! connection's channel is dropped (the session ended, or another client took it over). Nothing
//! listens to the clipboard while no client is connected.
//!
//! What the clipboard has for the client goes to the connection marked with the session's
//! validity flag, so a message still queued when the session ends never reaches the next client.
//! Clipboard contents are never logged: only that messages went.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use rmstsc_platform::ServerClipboard;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

use crate::gfx::EventSlot;
use crate::stats::ServerStats;

/// One session's share of the machine's clipboard; dropping it stops the sharing.
pub trait ClipboardShare: Send {
    /// The backend the session's clipboard channel drives.
    fn backend(&self) -> Box<dyn CliprdrBackend>;
}

impl ClipboardShare for ServerClipboard {
    fn backend(&self) -> Box<dyn CliprdrBackend> {
        ServerClipboard::backend(self)
    }
}

/// The machine's clipboard, as the server shares it.
pub trait ClipboardAccess: Send + Sync + 'static {
    /// Starts sharing the clipboard with one session; what it has for the client goes to
    /// `to_client`.
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>>;
}

/// This machine's clipboard, through the platform. The server uses it where it acts on the machine
/// (the real screen and input); tests that need the real clipboard inject it.
pub struct MachineClipboard;

impl ClipboardAccess for MachineClipboard {
    fn share(&self, to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Box<dyn ClipboardShare>> {
        Ok(Box::new(ServerClipboard::start(to_client)?))
    }
}

/// Builds each connection's clipboard backend.
pub(crate) struct ClipboardFactory {
    pub access: Arc<dyn ClipboardAccess>,
    pub events: EventSlot,
    pub stats: Arc<ServerStats>,
}

impl ServerEventSender for ClipboardFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sender);
        }
    }
}

impl CliprdrServerFactory for ClipboardFactory {}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let live = Arc::new(AtomicBool::new(true));
        let to_client = ToClient { events: self.events.clone(), live: live.clone(), stats: self.stats.clone() };
        match self.access.share(Box::new(to_client)) {
            Ok(share) => {
                ServerStats::bump(&self.stats.clipboard_shares_started);
                info!("sharing the clipboard with the session");
                Box::new(SessionClipboard { inner: Some(share.backend()), share: Some(share), live, stats: self.stats.clone() })
            }
            Err(error) => {
                warn!(error = format_args!("{error:#}"), "the clipboard cannot be shared with this session");
                Box::new(SessionClipboard { inner: None, share: None, live, stats: self.stats.clone() })
            }
        }
    }
}

/// Carries what the clipboard has for the client to the session it was started for.
struct ToClient {
    events: EventSlot,
    live: Arc<AtomicBool>,
    stats: Arc<ServerStats>,
}

impl std::fmt::Debug for ToClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToClient(..)")
    }
}

impl ClipboardMessageProxy for ToClient {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        if !self.live.load(Ordering::Relaxed) {
            return;
        }
        if let ClipboardMessage::Error(error) = &message {
            // The error's text describes the failure, not the clipboard's contents.
            warn!(%error, "the clipboard failed");
            return;
        }
        let Some(sender) = self.events.lock().ok().and_then(|slot| slot.clone()) else { return };
        let live = self.live.clone();
        // Nobody waits for the write: the clipboard's own thread must not block.
        let (completion, _) = tokio::sync::oneshot::channel();
        let event = ServerEvent::ClipboardWithValidity { message, completion, is_current: Box::new(move || live.load(Ordering::Relaxed)) };
        if sender.send(event).is_ok() {
            ServerStats::bump(&self.stats.clipboard_messages_to_client);
        }
    }
}

/// The clipboard channel's backend for one session: the platform's, with the share kept alive and
/// stopped (and its messages invalidated) when the channel is dropped. Without a share (it could
/// not be started) it offers and takes nothing.
struct SessionClipboard {
    inner: Option<Box<dyn CliprdrBackend>>,
    share: Option<Box<dyn ClipboardShare>>,
    live: Arc<AtomicBool>,
    stats: Arc<ServerStats>,
}

ironrdp_svc::impl_as_any!(SessionClipboard);

impl std::fmt::Debug for SessionClipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionClipboard").field("shared", &self.share.is_some()).finish()
    }
}

impl Drop for SessionClipboard {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Relaxed);
        drop(self.inner.take());
        if self.share.take().is_some() {
            ServerStats::bump(&self.stats.clipboard_shares_stopped);
            info!("stopped sharing the clipboard");
        }
    }
}

impl CliprdrBackend for SessionClipboard {
    fn temporary_directory(&self) -> &str {
        self.inner.as_deref().map_or("", |b| b.temporary_directory())
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        self.inner.as_deref().map_or(ClipboardGeneralCapabilityFlags::empty(), |b| b.client_capabilities())
    }

    fn on_ready(&mut self) {
        if let Some(b) = &mut self.inner {
            b.on_ready();
        }
    }

    fn on_request_format_list(&mut self) {
        if let Some(b) = &mut self.inner {
            b.on_request_format_list();
        }
    }

    fn on_format_list_response(&mut self, ok: bool) {
        if let Some(b) = &mut self.inner {
            b.on_format_list_response(ok);
        }
    }

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        if let Some(b) = &mut self.inner {
            b.on_process_negotiated_capabilities(capabilities);
        }
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if let Some(b) = &mut self.inner {
            b.on_remote_copy(available_formats);
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        if let Some(b) = &mut self.inner {
            b.on_format_data_request(request);
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if let Some(b) = &mut self.inner {
            b.on_format_data_response(response);
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        if let Some(b) = &mut self.inner {
            b.on_file_contents_request(request);
        }
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if let Some(b) = &mut self.inner {
            b.on_file_contents_response(response);
        }
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        if let Some(b) = &mut self.inner {
            b.on_lock(data_id);
        }
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        if let Some(b) = &mut self.inner {
            b.on_unlock(data_id);
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if let Some(b) = &mut self.inner {
            b.on_remote_file_list(files, clip_data_id);
        }
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        if let Some(b) = &mut self.inner {
            b.on_outgoing_locks_cleared(clip_data_ids);
        }
    }

    fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
        if let Some(b) = &mut self.inner {
            b.on_outgoing_locks_expired(clip_data_ids);
        }
    }

    fn now_ms(&self) -> u64 {
        match &self.inner {
            Some(b) => b.now_ms(),
            None => {
                use std::sync::OnceLock;
                use std::time::Instant;
                static EPOCH: OnceLock<Instant> = OnceLock::new();
                u64::try_from(EPOCH.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
            }
        }
    }

    fn elapsed_ms(&self, since: u64) -> u64 {
        match &self.inner {
            Some(b) => b.elapsed_ms(since),
            None => self.now_ms().saturating_sub(since),
        }
    }
}
