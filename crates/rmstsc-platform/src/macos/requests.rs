//! Pairs the session's answers with `MacClipboard`'s requests for what was copied there.
//!
//! `MacClipboard` takes the next answer for the one to its latest request and gives up when that
//! one is a failure. Windows often announces one copy several times (an application puts its formats
//! on the clipboard one after the other) and fails a request that arrives while an application still
//! has the clipboard open. The failed answer to the first request then ended the second one, and the
//! text was lost. Here answers to overtaken requests are dropped, and a failed one is asked again.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
    FormatDataRequest, FormatDataResponse, LockDataId,
};

/// How often a failed request is made again, and how long after the failure (times the attempt).
const RETRIES: u32 = 5;
const RETRY_AFTER: Duration = Duration::from_millis(100);
/// A request not answered for this long is no longer waited for: it may never have been sent.
const FORGET_AFTER: Duration = Duration::from_secs(10);

/// Text and images. The answer to a request for a file list takes another way (`on_remote_file_list`).
fn is_tracked(format: ClipboardFormatId) -> bool {
    matches!(format, ClipboardFormatId::CF_UNICODETEXT | ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5)
}

struct Sent {
    format: ClipboardFormatId,
    at: Instant,
    /// Something else was copied since.
    overtaken: bool,
}

#[derive(Default)]
struct State {
    /// The unanswered requests; they are answered in order.
    sent: VecDeque<Sent>,
    retry: Option<(ClipboardFormatId, Instant)>,
    /// How often the latest request was made again.
    retries: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    PassOn,
    Drop,
}

impl State {
    fn sending(&mut self, format: ClipboardFormatId, now: Instant) {
        self.retry = None;
        self.sent.push_back(Sent { format, at: now, overtaken: false });
    }

    /// Something was copied, here or there: what was asked for before is no longer wanted.
    fn copied(&mut self) {
        self.retry = None;
        self.retries = 0;
        for sent in &mut self.sent {
            sent.overtaken = true;
        }
    }

    fn answered(&mut self, failed: bool, now: Instant) -> Answer {
        while self.sent.front().is_some_and(|sent| now.saturating_duration_since(sent.at) > FORGET_AFTER) {
            self.sent.pop_front();
        }
        let Some(sent) = self.sent.pop_front() else { return Answer::PassOn };
        if sent.overtaken || !self.sent.is_empty() {
            return Answer::Drop;
        }
        if failed && self.retries < RETRIES {
            self.retries += 1;
            self.retry = Some((sent.format, now + RETRY_AFTER * self.retries));
            return Answer::Drop;
        }
        self.retries = 0;
        Answer::PassOn
    }

    fn due(&mut self, now: Instant) -> Option<ClipboardFormatId> {
        let (format, _) = self.retry.take_if(|(_, at)| *at <= now)?;
        self.sending(format, now);
        Some(format)
    }
}

/// The requests of one clipboard, shared by its proxy (the window's thread) and its backends (the
/// session's).
#[derive(Clone, Default)]
pub struct Requests(Arc<Mutex<State>>);

impl std::fmt::Debug for Requests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Requests")
    }
}

impl Requests {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Notes the clipboard's requests on their way to the session.
#[derive(Clone, Debug)]
pub struct Proxy {
    inner: Arc<Mutex<Box<dyn ClipboardMessageProxy>>>,
    pub requests: Requests,
}

impl Proxy {
    pub fn new(inner: impl ClipboardMessageProxy + 'static) -> Self {
        Self { inner: Arc::new(Mutex::new(Box::new(inner))), requests: Requests::default() }
    }

    fn pass_on(&self, message: ClipboardMessage) {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner).send_clipboard_message(message);
    }

    /// Makes a failed request again when it is time.
    pub fn retry_due(&self) {
        let due = self.requests.state().due(Instant::now());
        if let Some(format) = due {
            self.pass_on(ClipboardMessage::SendInitiatePaste(format));
        }
    }
}

impl ClipboardMessageProxy for Proxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        match &message {
            ClipboardMessage::SendInitiatePaste(format) if is_tracked(*format) => {
                let mut state = self.requests.state();
                state.retries = 0;
                state.sending(*format, Instant::now());
            }
            ClipboardMessage::SendInitiateCopy(_) | ClipboardMessage::SendInitiateFileCopy(_) => self.requests.state().copied(),
            _ => {}
        }
        self.pass_on(message);
    }
}

pub struct Factory {
    pub inner: Box<dyn CliprdrBackendFactory + Send>,
    pub requests: Requests,
}

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        *self.requests.state() = State::default();
        Box::new(Backend { inner: self.inner.build_cliprdr_backend(), requests: self.requests.clone() })
    }
}

/// `MacClipboard`'s backend, given only the answers it still wants.
#[derive(Debug)]
struct Backend {
    inner: Box<dyn CliprdrBackend>,
    requests: Requests,
}

ironrdp_svc::impl_as_any!(Backend);

impl CliprdrBackend for Backend {
    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let formats: Vec<u32> = available_formats.iter().map(|format| format.id().value()).collect();
        tracing::info!(?formats, "copied in the session");
        self.requests.state().copied();
        self.inner.on_remote_copy(available_formats);
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let failed = response.is_error();
        let answer = self.requests.state().answered(failed, Instant::now());
        // Its size only: what was copied is nobody else's business.
        tracing::info!(bytes = response.data().len(), failed, ?answer, "clipboard data from the session");
        if answer == Answer::PassOn {
            self.inner.on_format_data_response(response);
        }
    }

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
        self.inner.on_request_format_list();
    }
    fn on_format_list_response(&mut self, ok: bool) {
        self.inner.on_format_list_response(ok);
    }
    fn on_process_negotiated_capabilities(&mut self, capabilities: ClipboardGeneralCapabilityFlags) {
        self.inner.on_process_negotiated_capabilities(capabilities);
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.inner.on_format_data_request(request);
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
mod tests {
    use super::*;

    const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;

    #[test]
    fn a_failed_answer_to_an_overtaken_request_does_not_end_the_next_one() {
        let now = Instant::now();
        // The second announcement comes before the second request, or both requests are out at once.
        for announced_between in [true, false] {
            let mut state = State::default();
            state.sending(TEXT, now);
            if announced_between {
                state.copied();
            }
            state.sending(TEXT, now);
            assert_eq!(state.answered(true, now), Answer::Drop);
            assert_eq!(state.due(now + RETRY_AFTER * 9), None, "nobody wants that one again");
            assert_eq!(state.answered(false, now), Answer::PassOn);
        }
    }

    #[test]
    fn a_failed_request_is_made_again_a_few_times() {
        let mut now = Instant::now();
        let mut state = State::default();
        state.sending(TEXT, now);
        for _ in 0..RETRIES {
            assert_eq!(state.answered(true, now), Answer::Drop);
            assert_eq!(state.due(now), None, "not at once");
            now += RETRY_AFTER * RETRIES;
            assert_eq!(state.due(now), Some(TEXT));
            assert_eq!(state.due(now), None, "once per failure");
        }
        assert_eq!(state.answered(true, now), Answer::PassOn, "then it is given up");
    }

    #[test]
    fn a_new_copy_ends_the_retries_and_a_lost_request_is_forgotten() {
        let now = Instant::now();
        let mut state = State::default();
        state.sending(TEXT, now);
        assert_eq!(state.answered(true, now), Answer::Drop);
        state.copied();
        assert_eq!(state.due(now + RETRY_AFTER * 9), None);
        state.sending(TEXT, now);
        let later = now + FORGET_AFTER + Duration::from_secs(1);
        state.copied();
        state.sending(TEXT, later);
        assert_eq!(state.answered(false, later), Answer::PassOn, "the first was never answered");
    }
}
