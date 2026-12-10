//! One clipboard backend factory shared by every engine run of a session.
//!
//! IronRDP takes a factory per `RdpClient`, and the supervisor builds a new client for each engine
//! run. The OS clipboard behind the factory lives on the window's thread (Windows only delivers its
//! notifications to a thread that pumps window messages), so the window makes one factory and each
//! run gets a cheap handle to it.

use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};

#[derive(Clone)]
pub struct ClipboardFactory(Arc<Mutex<Box<dyn CliprdrBackendFactory + Send>>>);

impl ClipboardFactory {
    pub fn new(factory: Box<dyn CliprdrBackendFactory + Send>) -> Self {
        Self(Arc::new(Mutex::new(factory)))
    }
}

impl std::fmt::Debug for ClipboardFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipboardFactory")
    }
}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        // A panic while building a backend leaves nothing half-changed, so a poisoned lock is safe.
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).build_cliprdr_backend()
    }
}
