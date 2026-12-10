//! The OS clipboard, shared with the remote session (CLIPRDR).

use ironrdp_cliprdr::backend::CliprdrBackendFactory;

/// The local end of clipboard redirection. Lives on the window's thread for the whole program:
/// on Windows it owns a hidden window whose clipboard notifications that thread's message loop
/// delivers.
pub trait ClipboardAdapter {
    /// Whether the clipboard can be shared at all.
    fn is_available(&self) -> bool;
    /// A factory for the session: IronRDP builds a backend from it on every (re)connect. `None`
    /// when the clipboard is unavailable.
    fn backend_factory(&self) -> Option<Box<dyn CliprdrBackendFactory + Send>>;
}
