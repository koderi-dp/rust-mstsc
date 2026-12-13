//! In-memory pipes: the agent link inside one process (tests). A pipe has a reading half and a
//! writing half; reads block until there are bytes or the writer is gone (then `Ok(0)`), writes
//! fail with `BrokenPipe` once the reader is gone. [`Cut`] breaks pipes from outside, as a dying
//! agent process would.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::Streams;

#[derive(Default)]
struct State {
    bytes: VecDeque<u8>,
    writer_gone: bool,
    reader_gone: bool,
}

#[derive(Default)]
struct Pipe {
    state: Mutex<State>,
    changed: Condvar,
}

impl Pipe {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close(&self, reader: bool, writer: bool) {
        let mut state = self.lock();
        state.reader_gone |= reader;
        state.writer_gone |= writer;
        if reader {
            state.bytes.clear();
        }
        self.changed.notify_all();
    }
}

/// The reading half of a pipe.
pub struct PipeReader(Arc<Pipe>);

/// The writing half of a pipe.
pub struct PipeWriter(Arc<Pipe>);

/// One pipe.
pub fn pipe() -> (PipeReader, PipeWriter) {
    let pipe = Arc::new(Pipe::default());
    (PipeReader(pipe.clone()), PipeWriter(pipe))
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.0.lock();
        while state.bytes.is_empty() && !state.writer_gone && !state.reader_gone {
            state = self.0.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let n = buf.len().min(state.bytes.len());
        for (slot, byte) in buf.iter_mut().zip(state.bytes.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        self.0.close(true, false);
    }
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.0.lock();
        if state.reader_gone || state.writer_gone {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the pipe is closed"));
        }
        state.bytes.extend(buf);
        self.0.changed.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        self.0.close(false, true);
    }
}

/// Breaks pipes from outside: what is in them is lost, reads end, writes fail.
#[derive(Clone)]
pub struct Cut(Vec<Arc<Pipe>>);

impl Cut {
    pub fn cut(&self) {
        for pipe in &self.0 {
            pipe.close(true, true);
        }
    }
}

/// A connection: the service's streams, the agent's, and what cuts both directions.
pub fn duplex() -> (Streams, Streams, Cut) {
    let (to_agent_reader, to_agent_writer) = pipe();
    let (to_service_reader, to_service_writer) = pipe();
    let cut = Cut(vec![to_agent_reader.0.clone(), to_service_reader.0.clone()]);
    (Streams::new(to_service_reader, to_agent_writer), Streams::new(to_agent_reader, to_service_writer), cut)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn bytes_flow_and_each_end_sees_the_other_go() {
        let (mut reader, mut writer) = pipe();
        writer.write_all(b"abc").unwrap();
        let mut buf = [0u8; 2];
        assert_eq!(reader.read(&mut buf).unwrap(), 2);
        drop(writer);
        assert_eq!(reader.read(&mut buf).unwrap(), 1, "what was written before the end is still read");
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        let (reader, mut writer) = pipe();
        drop(reader);
        assert_eq!(writer.write(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_cut_ends_a_blocked_read_and_fails_writes() {
        let (service, mut agent, cut) = duplex();
        let blocked = std::thread::spawn(move || {
            let mut buf = [0u8; 4];
            agent.reader.read(&mut buf).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        cut.cut();
        assert_eq!(blocked.join().unwrap(), 0);
        let Streams { mut writer, .. } = service;
        assert_eq!(writer.write(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }
}
