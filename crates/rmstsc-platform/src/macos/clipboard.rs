//! IronRDP's macOS clipboard backend (`MacClipboard`): text, images and files both ways. It works
//! on the main thread only and has no notifications: the window's event loop polls it.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{ClipboardMessageProxy, CliprdrBackendFactory};
use ironrdp_cliprdr_native::MacClipboard;
use objc2_app_kit::NSPasteboard;

use super::requests::{Factory, Proxy};
use crate::clipboard::ClipboardAdapter;

/// How soon to poll again: to notice something copied here, or a request from the session.
const IDLE: Duration = Duration::from_millis(100);
/// The same while data is on its way (each file chunk takes a poll).
const BUSY: Duration = Duration::from_millis(15);

/// A program that copies empties the pasteboard, which changes its count, and fills it afterwards,
/// which does not. `MacClipboard` looks once per count, so it is kept from looking too early: until
/// the count has been still for `SETTLE`, and an empty pasteboard until `EMPTY_AFTER`.
const SETTLE: Duration = Duration::from_millis(60);
const EMPTY_AFTER: Duration = Duration::from_secs(1);

pub struct Clipboard(RefCell<State>);

struct State {
    clipboard: MacClipboard,
    proxy: Proxy,
    settling: Settling,
}

/// Whether the pasteboard's present content is complete.
struct Settling {
    count: isize,
    /// When the count was seen to change, until the content was taken.
    changed: Option<Instant>,
}

impl Settling {
    fn is_settled(&mut self, now: Instant, count: isize, is_empty: impl FnOnce() -> bool) -> bool {
        if count != self.count {
            self.count = count;
            self.changed = Some(now);
        }
        let Some(changed) = self.changed else { return true };
        let still_for = now.saturating_duration_since(changed);
        let settled = still_for >= SETTLE && (still_for >= EMPTY_AFTER || !is_empty());
        if settled {
            self.changed = None;
        }
        settled
    }
}

/// The pasteboard's change count. On the main thread only.
fn change_count() -> isize {
    // SAFETY: On the main thread (`create` checks it and `Clipboard` is not `Send`).
    let pasteboard = unsafe { NSPasteboard::generalPasteboard() };
    // SAFETY: As above, on a retained pasteboard.
    unsafe { pasteboard.changeCount() }
}

/// Nothing is on the pasteboard (only the types are looked at). On the main thread only.
fn is_empty() -> bool {
    // SAFETY: On the main thread (`create` checks it and `Clipboard` is not `Send`).
    let pasteboard = unsafe { NSPasteboard::generalPasteboard() };
    // SAFETY: As above, on a retained pasteboard.
    unsafe { pasteboard.types() }.is_none_or(|types| types.is_empty())
}

/// Makes the clipboard on the calling thread, which must be the main thread.
pub fn create(proxy: impl ClipboardMessageProxy + 'static) -> anyhow::Result<Clipboard> {
    // SAFETY: No arguments, always safe to call.
    if unsafe { libc::pthread_main_np() } != 1 {
        anyhow::bail!("the macOS clipboard works on the main thread only");
    }
    let settling = Settling { count: change_count(), changed: None };
    let proxy = Proxy::new(proxy);
    Ok(Clipboard(RefCell::new(State { clipboard: MacClipboard::new(proxy.clone())?, proxy, settling })))
}

impl ClipboardAdapter for Clipboard {
    fn is_available(&self) -> bool {
        true
    }

    fn backend_factory(&self) -> Option<Box<dyn CliprdrBackendFactory + Send>> {
        let state = self.0.borrow();
        Some(Box::new(Factory { inner: state.clipboard.backend_factory(), requests: state.proxy.requests.clone() }))
    }

    fn poll(&self) -> Option<Duration> {
        // Borrowed already only if AppKit called back into the event loop from within a poll.
        let Ok(mut state) = self.0.try_borrow_mut() else { return Some(BUSY) };
        let State { clipboard, proxy, settling } = &mut *state;
        proxy.retry_due();
        if !settling.is_settled(Instant::now(), change_count(), is_empty) {
            return Some(BUSY);
        }
        let before = change_count();
        clipboard.poll();
        // What the session put on the pasteboard is complete. (A copy by another program at this
        // very moment is then taken as it is at the next poll.)
        if before == settling.count {
            settling.count = change_count();
        }
        Some(if clipboard.needs_poll() { BUSY } else { IDLE })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_taken_only_once_it_is_complete() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut settling = Settling { count: 1, changed: None };
        assert!(settling.is_settled(at(0), 1, || true), "nothing changed: requests are answered at once");
        assert!(!settling.is_settled(at(10), 2, || true), "just emptied");
        assert!(!settling.is_settled(at(40), 2, || false), "filled, but perhaps not completely");
        assert!(settling.is_settled(at(70), 2, || false));
        assert!(settling.is_settled(at(71), 2, || false), "and stays settled");
        assert!(!settling.is_settled(at(100), 3, || true));
        assert!(!settling.is_settled(at(200), 3, || true), "a slow program has not filled it yet");
        assert!(!settling.is_settled(at(220), 4, || false), "another copy starts anew");
        assert!(settling.is_settled(at(280), 4, || false));
        assert!(!settling.is_settled(at(300), 5, || true));
        assert!(settling.is_settled(at(1300), 5, || true), "emptied for good");
    }
}
