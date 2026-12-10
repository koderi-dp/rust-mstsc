//! The session's view of its TCP connection: round-trip time and traffic, read from the OS.

use std::fmt;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use rmstsc_platform::{LinkStats, link_stats};

/// A duplicate of the current session socket, shared with the window or the CLI. IronRDP owns the
/// stream itself, so the only way to ask the OS about the connection is through a duplicate.
#[derive(Clone, Default)]
pub struct SharedLink(Arc<Mutex<Option<socket2::Socket>>>);

impl fmt::Debug for SharedLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SharedLink")
    }
}

impl SharedLink {
    /// Keeps a duplicate of this connection's socket, closing the duplicate of an earlier one.
    pub(crate) fn attach(&self, stream: &tokio::net::TcpStream) -> io::Result<()> {
        let duplicate = socket2::SockRef::from(stream).try_clone()?;
        let earlier = self.0.lock().unwrap_or_else(PoisonError::into_inner).replace(duplicate);
        drop(earlier);
        Ok(())
    }

    /// Closes the duplicate. While it is open the OS keeps the connection open, even after IronRDP
    /// has closed its own handle.
    pub(crate) fn detach(&self) {
        let earlier = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(earlier);
    }

    /// The current connection's statistics; `None` without a connection, where the OS has none, or
    /// when asking fails.
    pub fn stats(&self) -> Option<LinkStats> {
        let socket = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let socket = socket.as_ref()?;
        match link_stats(&socket2::SockRef::from(socket)) {
            Ok(stats) => stats,
            Err(error) => {
                tracing::debug!(kind = ?error.kind(), "cannot read the session socket's statistics");
                None
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    async fn connected_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    #[test]
    fn a_link_without_a_connection_has_no_statistics() {
        assert_eq!(SharedLink::default().stats(), None);
        assert_eq!(format!("{:?}", SharedLink::default()), "SharedLink");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[tokio::test]
    async fn the_duplicate_keeps_the_connection_open_until_detached() {
        let (client, mut server) = connected_pair().await;
        let link = SharedLink::default();
        link.attach(&client).unwrap();
        drop(client);
        assert!(link.stats().is_some(), "the duplicate still sees the connection");
        // The server sees the end of the stream only once the duplicate is closed too.
        let mut buffer = [0u8; 1];
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), server.read(&mut buffer)).await;
        assert!(early.is_err(), "the connection closed while a duplicate was held");
        link.detach();
        assert_eq!(link.stats(), None);
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), server.read(&mut buffer)).await;
        assert_eq!(read.unwrap().unwrap(), 0);
    }
}
