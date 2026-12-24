//! The OS clipboard, shared with the remote session (CLIPRDR): the client's side
//! ([`ClipboardAdapter`]) and the standalone server's ([`ServerClipboard`]).

use ironrdp_cliprdr::backend::{ClipboardMessageProxy, CliprdrBackend, CliprdrBackendFactory};

/// The local end of clipboard redirection. Lives on the window's thread for the whole program:
/// on Windows it owns a hidden window whose clipboard notifications that thread's message loop
/// delivers.
pub trait ClipboardAdapter {
    /// Whether the clipboard can be shared at all.
    fn is_available(&self) -> bool;
    /// A factory for the session: IronRDP builds a backend from it on every (re)connect. `None`
    /// when the clipboard is unavailable.
    fn backend_factory(&self) -> Option<Box<dyn CliprdrBackendFactory + Send>>;
    /// Does the clipboard's pending work and says how soon to call this again while a session runs.
    /// `None`: never, the OS notifies the clipboard itself (Windows). Call it on the window's thread.
    fn poll(&self) -> Option<std::time::Duration> {
        None
    }
}

/// Whether this OS's clipboard can be shared by the standalone server.
pub fn server_clipboard_supported() -> bool {
    cfg!(windows)
}

/// This machine's clipboard, shared with one client of the standalone server for as long as it
/// lives. Windows: IronRDP's `WinClipboard`, text, images and files both ways, on a thread of its
/// own (a single-threaded apartment with a message loop, which the clipboard's hidden window and
/// OLE need). Dropping it stops listening to the clipboard; the thread then ends by itself (not
/// waited for: a clipboard that still owes the client's data to another program may take a while).
pub struct ServerClipboard {
    #[cfg(windows)]
    inner: crate::windows::clipboard::ServerThread,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl ServerClipboard {
    /// Starts sharing; what the clipboard has for the client goes to `to_client`.
    pub fn start(to_client: Box<dyn ClipboardMessageProxy>) -> anyhow::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::clipboard::ServerThread::start(to_client)? })
        }
        #[cfg(not(windows))]
        {
            drop(to_client);
            anyhow::bail!("sharing the clipboard is not supported on this operating system")
        }
    }

    /// The backend the server's clipboard channel drives.
    pub fn backend(&self) -> Box<dyn CliprdrBackend> {
        #[cfg(windows)]
        {
            self.inner.backend()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    #[derive(Debug)]
    struct Nowhere;

    impl ironrdp_cliprdr::backend::ClipboardMessageProxy for Nowhere {
        fn send_clipboard_message(&self, _message: ironrdp_cliprdr::backend::ClipboardMessage) {}
    }

    #[test]
    fn other_systems_cannot_share_the_clipboard_from_the_server() {
        assert!(!super::server_clipboard_supported());
        assert!(super::ServerClipboard::start(Box::new(Nowhere)).is_err());
    }
}
