use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy};

/// Drops every message: these tests only build the clipboard, they never copy or paste.
#[derive(Debug)]
struct Ignore;

impl ClipboardMessageProxy for Ignore {
    fn send_clipboard_message(&self, _message: ClipboardMessage) {}
}

#[test]
fn fallback_clipboard_is_unavailable_and_returns_no_factory() {
    let clipboard = rmstsc_platform::fallback_clipboard();
    assert!(!clipboard.is_available());
    assert!(clipboard.backend_factory().is_none());
}

#[cfg(windows)]
#[test]
fn windows_clipboard_builds_a_backend_for_every_connection() {
    let clipboard = rmstsc_platform::clipboard(Ignore);
    assert!(clipboard.is_available());
    let factory = clipboard.backend_factory().expect("an available clipboard gives a factory");
    // A reconnect re-initialises the clipboard channel with a new backend from the same factory.
    let _first = factory.build_cliprdr_backend();
    let _second = factory.build_cliprdr_backend();
}

#[cfg(windows)]
#[test]
fn windows_clipboard_can_be_created_again_on_the_same_thread() {
    // The hidden window's class is registered once per process; a second clipboard reuses it.
    let first = rmstsc_platform::clipboard(Ignore);
    drop(first);
    let second = rmstsc_platform::clipboard(Ignore);
    assert!(second.is_available());
}

#[cfg(not(windows))]
#[test]
fn other_systems_use_the_fallback_for_now() {
    assert!(!rmstsc_platform::clipboard(Ignore).is_available());
}
