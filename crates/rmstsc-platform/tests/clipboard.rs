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

/// IronRDP registers the clipboard's hidden window class with a check-then-register that races
/// when two threads create their first clipboard at once. The app creates one, on one thread; the
/// tests take turns.
#[cfg(windows)]
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
#[test]
fn windows_clipboard_builds_a_backend_for_every_connection() {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // The hidden window's class is registered once per process; a second clipboard reuses it.
    let first = rmstsc_platform::clipboard(Ignore);
    drop(first);
    let second = rmstsc_platform::clipboard(Ignore);
    assert!(second.is_available());
}

/// Tests run off the main thread, the only one macOS' clipboard works on.
#[cfg(target_os = "macos")]
#[test]
fn the_macos_clipboard_is_refused_off_the_main_thread() {
    assert!(!rmstsc_platform::clipboard(Ignore).is_available());
}

#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn other_systems_use_the_fallback_for_now() {
    assert!(!rmstsc_platform::clipboard(Ignore).is_available());
}
