//! IronRDP's Windows clipboard backend (`WinClipboard`). It owns its OLE use and its hidden window
//! itself, but needs a thread that already is a single-threaded apartment for files from the
//! remote side. The window's clipboard is made on the winit event loop's thread, made an apartment
//! here first ([`create`]); the standalone server's runs on a thread of its own with a message loop
//! ([`ServerThread`]).

use std::sync::mpsc;

use ironrdp_cliprdr::backend::{ClipboardMessage, ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr_native::WinClipboard;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_QUIT};

use crate::clipboard::ClipboardAdapter;

/// The window's clipboard, with the OLE initialisation it needs held on its thread.
pub struct Clipboard {
    inner: Option<WinClipboard>,
    /// The thread that initialised OLE for the clipboard, if it did.
    ole_thread: Option<u32>,
}

/// Copied files are offered both ways, as in mstsc; IronRDP's client answers the file stream
/// requests that come back through the proxy.
const FILE_TRANSFER: bool = true;

/// Makes the clipboard on the calling thread (the window's).
///
/// `WinClipboard` puts the remote side's files on this machine's clipboard (an OLE data object
/// with delayed file contents) only when its thread already is a single-threaded apartment. The
/// window's thread becomes one only when winit creates the window (OLE for drag and drop), which
/// is after the clipboard is made, so the thread is made one here first, as winit would. winit's
/// own `OleInitialize` then only adds a reference.
pub fn create(proxy: impl ClipboardMessageProxy + 'static) -> anyhow::Result<Clipboard> {
    // SAFETY: No reserved pointer. Balanced in `Drop` on this thread when it succeeded (S_OK and
    // S_FALSE alike); a thread already in the multithreaded apartment fails, and is left alone.
    let ole = unsafe { OleInitialize(None) };
    if let Err(error) = &ole {
        tracing::warn!(%error, "the window's thread cannot use OLE: files from the session cannot be pasted here");
    }
    // SAFETY: Always safe to call.
    let ole_thread = ole.is_ok().then(|| unsafe { GetCurrentThreadId() });
    let mut clipboard = Clipboard { inner: None, ole_thread };
    clipboard.inner = Some(WinClipboard::with_file_transfer(proxy, FILE_TRANSFER)?);
    Ok(clipboard)
}

impl ClipboardAdapter for Clipboard {
    fn is_available(&self) -> bool {
        self.inner.is_some()
    }
    fn backend_factory(&self) -> Option<Box<dyn CliprdrBackendFactory + Send>> {
        self.inner.as_ref().map(WinClipboard::backend_factory)
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // The clipboard releases its own OLE first.
        drop(self.inner.take());
        // SAFETY: Always safe to call.
        if self.ole_thread.is_some_and(|thread| thread == unsafe { GetCurrentThreadId() }) {
            // SAFETY: Balances the successful `OleInitialize` of `create`, on the same thread.
            unsafe { OleUninitialize() };
        }
        // Dropped on another thread, the reference stays: OLE must be released where it was taken.
    }
}

#[derive(Debug)]
struct BoxedProxy(Box<dyn ClipboardMessageProxy>);

impl ClipboardMessageProxy for BoxedProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        self.0.send_clipboard_message(message);
    }
}

/// The server's clipboard thread: a single-threaded apartment (OLE, for pasting the client's files
/// into Explorer) with a message loop for `WinClipboard`'s hidden window, which ends when the
/// value is dropped.
pub struct ServerThread {
    factory: Box<dyn CliprdrBackendFactory + Send>,
    thread_id: u32,
}

impl ServerThread {
    pub fn start(to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("rmstsc-clipboard".into()).spawn(move || {
            // SAFETY: No reserved pointer; balanced below on this thread when it succeeded.
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            if let Err(error) = com.ok() {
                // Text and images still work; OLE, which pasting the client's files needs, does not.
                tracing::warn!(%error, "the clipboard's thread has no single-threaded apartment: the client's files cannot be pasted here");
            }
            let com = com.is_ok();
            match WinClipboard::with_file_transfer(BoxedProxy(to_client), FILE_TRANSFER) {
                Ok(clipboard) => {
                    // SAFETY: Always safe to call.
                    let thread_id = unsafe { GetCurrentThreadId() };
                    // The window exists, so this thread has a message queue for `WM_QUIT`.
                    if ready_tx.send(Ok((clipboard.backend_factory(), thread_id))).is_ok() {
                        pump_until_quit();
                    }
                    drop(clipboard);
                }
                Err(error) => drop(ready_tx.send(Err(anyhow::anyhow!("cannot share the clipboard: {error}")))),
            }
            if com {
                // SAFETY: Balances the successful `CoInitializeEx` above, after the clipboard (and
                // its OLE) was released.
                unsafe { CoUninitialize() };
            }
        })?;
        let (factory, thread_id) = ready_rx.recv().map_err(|_| anyhow::anyhow!("the clipboard thread ended at its start"))??;
        Ok(Self { factory, thread_id })
    }

    pub fn backend(&self) -> Box<dyn CliprdrBackend> {
        self.factory.build_cliprdr_backend()
    }
}

/// Dispatches this thread's messages until `WM_QUIT` (or an error).
fn pump_until_quit() {
    let mut message = MSG::default();
    // SAFETY: `message` is valid for writes; a null window takes every message of this thread.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: `message` was just filled by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

impl Drop for ServerThread {
    fn drop(&mut self) {
        // SAFETY: Posting is safe from any thread; the clipboard thread ends its loop on it.
        if let Err(error) = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) } {
            tracing::warn!(%error, "cannot stop the clipboard thread");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::*;

    #[derive(Debug, Default)]
    struct Count(Arc<Mutex<usize>>);

    impl ClipboardMessageProxy for Count {
        fn send_clipboard_message(&self, _message: ClipboardMessage) {
            *self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        }
    }

    /// The apartment of the calling thread, `None` without COM.
    fn apartment() -> Option<windows::Win32::System::Com::APTTYPE> {
        use windows::Win32::System::Com::{APTTYPE, APTTYPEQUALIFIER, CoGetApartmentType};
        let mut kind = APTTYPE::default();
        let mut qualifier = APTTYPEQUALIFIER::default();
        // SAFETY: Both pointers are valid for writes.
        unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }.ok().map(|()| kind)
    }

    /// The window's clipboard is made before winit creates the window, whose drag and drop is what
    /// initialises OLE on that thread; `WinClipboard` puts remote files on the clipboard only on a
    /// thread that already is a single-threaded apartment. So `create` makes the thread one, for
    /// the clipboard's lifetime. Creates no window message traffic and leaves this machine's
    /// clipboard alone (nothing is announced or set without a session).
    fn is_sta(kind: Option<windows::Win32::System::Com::APTTYPE>) -> bool {
        use windows::Win32::System::Com::{APTTYPE_MAINSTA, APTTYPE_STA};
        matches!(kind, Some(APTTYPE_STA | APTTYPE_MAINSTA))
    }

    #[test]
    fn the_windows_clipboard_can_put_remote_files_on_a_thread_without_com() {
        std::thread::spawn(|| {
            assert!(!is_sta(apartment()), "a new thread is no single-threaded apartment");
            let clipboard = create(Count::default()).unwrap();
            let kind = apartment();
            assert!(is_sta(kind), "the clipboard's thread is a single-threaded apartment: {kind:?}");
            drop(clipboard);
            // Without its own COM the thread may still count as the process's implicit
            // multithreaded apartment, if another thread keeps that one alive.
            assert!(!is_sta(apartment()), "dropping the clipboard balances its initialisation");
        })
        .join()
        .unwrap();
    }

    /// On a thread that already has OLE (winit's, once a window exists) the clipboard adds to it
    /// and takes only its own share away again.
    #[test]
    fn the_windows_clipboard_keeps_an_existing_apartment() {
        use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
        std::thread::spawn(|| {
            // SAFETY: A thread of this test, balanced below.
            unsafe { OleInitialize(None) }.unwrap();
            drop(create(Count::default()).unwrap());
            assert!(is_sta(apartment()), "the thread's own initialisation is left in place");
            // SAFETY: Balances the `OleInitialize` above, on the same thread.
            unsafe { OleUninitialize() };
            assert!(!is_sta(apartment()));
        })
        .join()
        .unwrap();
    }

    /// Starts and stops the server's clipboard thread without driving a session: nothing is read
    /// from or put on this machine's clipboard (the user may be using it), and nothing is announced.
    #[test]
    fn the_servers_clipboard_thread_starts_and_stops() {
        for _ in 0..3 {
            let messages = Arc::new(Mutex::new(0));
            let shared = ServerThread::start(Box::new(Count(messages.clone()))).unwrap();
            drop(shared.backend());
            let thread_id = shared.thread_id;
            drop(shared);
            // The thread leaves its loop: posting to it fails once its queue is gone.
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                // SAFETY: Posting a no-op message is safe from any thread.
                let gone = unsafe { PostThreadMessageW(thread_id, windows::Win32::UI::WindowsAndMessaging::WM_NULL, WPARAM(0), LPARAM(0)) }.is_err();
                if gone {
                    break;
                }
                assert!(Instant::now() < end, "the clipboard thread did not end");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(*messages.lock().unwrap(), 0, "nothing was announced without a session");
        }
    }
}
