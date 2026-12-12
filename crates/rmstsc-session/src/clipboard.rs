//! One clipboard backend factory shared by every engine run of a session.
//!
//! IronRDP takes a factory per `RdpClient`, and the supervisor builds a new client for each engine
//! run. The OS clipboard behind the factory lives on the window's thread (Windows only delivers its
//! notifications to a thread that pumps window messages), so the window makes one factory and each
//! run gets a cheap handle to it.
//!
//! The factory also knows whether the current clipboard channel has been asked for its format list
//! (the server's Monitor Ready): only from then on may the local clipboard's messages go to it.
//! That is the channel's own state, in the order IronRDP processed the server's messages, so the
//! engine run decides by it which clipboard messages to pass on, rather than by when it, or the
//! supervisor, heard that the connection is up (the answer to Monitor Ready can arrive before
//! that news does). Messages made before (a copy while connecting, or for the previous channel)
//! are dropped: the clipboard announces itself again when it is asked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};

#[derive(Clone)]
pub struct ClipboardFactory {
    inner: Arc<Mutex<Box<dyn CliprdrBackendFactory + Send>>>,
    /// The current channel got Monitor Ready (its backend was asked for the format list).
    asked: Arc<AtomicBool>,
}

impl ClipboardFactory {
    pub fn new(factory: Box<dyn CliprdrBackendFactory + Send>) -> Self {
        Self { inner: Arc::new(Mutex::new(factory)), asked: Arc::default() }
    }

    /// Whether the local clipboard's messages may go to the current channel: it was asked for the
    /// format list since it was built, and no new engine run started since.
    pub(crate) fn accepts_messages(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    /// A new engine run starts: nothing goes to a channel until the new one asks.
    pub(crate) fn run_started(&self) {
        self.asked.store(false, Ordering::SeqCst);
    }
}

impl std::fmt::Debug for ClipboardFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipboardFactory")
    }
}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        // A new channel (connection or reconnection): closed until its Monitor Ready.
        self.asked.store(false, Ordering::SeqCst);
        // A panic while building a backend leaves nothing half-changed, so a poisoned lock is safe.
        let inner = self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).build_cliprdr_backend();
        Box::new(ChannelBackend { inner, asked: self.asked.clone() })
    }
}

/// The window's backend for one channel, noting when the channel asks for the format list.
#[derive(Debug)]
struct ChannelBackend {
    inner: Box<dyn CliprdrBackend>,
    asked: Arc<AtomicBool>,
}

ironrdp_pdu::ironrdp_core::impl_as_any!(ChannelBackend);

impl CliprdrBackend for ChannelBackend {
    fn temporary_directory(&self) -> &str {
        self.inner.temporary_directory()
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        self.inner.client_capabilities()
    }

    fn on_ready(&mut self) {
        self.inner.on_ready();
    }

    fn on_request_format_list(&mut self) {
        // Open before the backend is asked: its answer may be on its way at once.
        self.asked.store(true, Ordering::SeqCst);
        self.inner.on_request_format_list();
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.inner.on_format_list_response(ok);
    }

    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.inner.on_process_negotiated_capabilities(capabilities);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.inner.on_remote_copy(available_formats);
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.inner.on_format_data_response(response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.inner.on_file_contents_request(request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.inner.on_file_contents_response(response);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        self.inner.on_lock(data_id);
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.inner.on_unlock(data_id);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.inner.on_remote_file_list(files, clip_data_id);
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_cleared(clip_data_ids);
    }

    fn on_outgoing_locks_expired(&mut self, clip_data_ids: &[LockDataId]) {
        self.inner.on_outgoing_locks_expired(clip_data_ids);
    }

    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    fn elapsed_ms(&self, since: u64) -> u64 {
        self.inner.elapsed_ms(since)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct Quiet;

    ironrdp_pdu::ironrdp_core::impl_as_any!(Quiet);

    impl CliprdrBackend for Quiet {
        fn temporary_directory(&self) -> &str {
            ".cliprdr"
        }
        fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
            ClipboardGeneralCapabilityFlags::empty()
        }
        fn on_ready(&mut self) {}
        fn on_request_format_list(&mut self) {}
        fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}
        fn on_remote_copy(&mut self, _available_formats: &[ClipboardFormat]) {}
        fn on_format_data_request(&mut self, _request: FormatDataRequest) {}
        fn on_format_data_response(&mut self, _response: FormatDataResponse<'_>) {}
        fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
        fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
        fn on_lock(&mut self, _data_id: LockDataId) {}
        fn on_unlock(&mut self, _data_id: LockDataId) {}
    }

    struct Quiets;

    impl CliprdrBackendFactory for Quiets {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            Box::new(Quiet)
        }
    }

    #[test]
    fn messages_go_to_a_channel_only_after_its_monitor_ready() {
        let factory = ClipboardFactory::new(Box::new(Quiets));
        let run = factory.clone();
        assert!(!run.accepts_messages(), "nothing before a channel exists");
        let mut first = factory.build_cliprdr_backend();
        assert!(!run.accepts_messages(), "nor before the channel was asked for the format list");
        first.on_request_format_list();
        assert!(run.accepts_messages());
        // A reconnection builds a new channel: closed again until it asks.
        let mut second = factory.build_cliprdr_backend();
        assert!(!run.accepts_messages());
        second.on_request_format_list();
        assert!(run.accepts_messages());
        // A new engine run: closed until its channel asks.
        run.run_started();
        assert!(!factory.accepts_messages());
    }
}
