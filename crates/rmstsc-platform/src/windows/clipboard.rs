//! IronRDP's Windows clipboard backend (`WinClipboard`). It owns OLE and its hidden window itself,
//! so nothing here needs `unsafe`; it must only be created on a thread that pumps window messages
//! (the winit event loop's thread).

use ironrdp_cliprdr::backend::{ClipboardMessageProxy, CliprdrBackendFactory};
use ironrdp_cliprdr_native::WinClipboard;

use crate::clipboard::ClipboardAdapter;

pub struct Clipboard(WinClipboard);

/// Copied files are offered both ways, as in mstsc; IronRDP's client answers the file stream
/// requests that come back through the proxy.
const FILE_TRANSFER: bool = true;

pub fn create(proxy: impl ClipboardMessageProxy + 'static) -> anyhow::Result<Clipboard> {
    Ok(Clipboard(WinClipboard::with_file_transfer(proxy, FILE_TRANSFER)?))
}

impl ClipboardAdapter for Clipboard {
    fn is_available(&self) -> bool {
        true
    }
    fn backend_factory(&self) -> Option<Box<dyn CliprdrBackendFactory + Send>> {
        Some(self.0.backend_factory())
    }
}
