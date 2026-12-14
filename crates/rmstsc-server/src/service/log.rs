//! The service's and the agents' log: a file in the data directory, rotated by size (the file
//! that is full becomes `<name>.1`, replacing the one before), so the log never holds more than
//! twice [`LOG_LIMIT`]. The same rules as plan 5's console output hold for what is written: no
//! names of failed logons, no input, no clipboard contents, no passwords; and the same filter
//! (information and above, no general log-level option).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::prelude::*;

/// The most one log file holds before it is rotated.
pub const LOG_LIMIT: u64 = 4 * 1024 * 1024;

/// A log file that is rotated once it would grow past its limit.
pub struct RotatingFile {
    path: PathBuf,
    limit: u64,
    file: Option<File>,
    written: u64,
}

impl RotatingFile {
    /// Appends to `path` (made if missing).
    pub fn open(path: &Path, limit: u64) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let written = file.metadata()?.len();
        Ok(Self { path: path.to_owned(), limit, file: Some(file), written })
    }

    /// The file that took the last full one's place: `<name>.1`.
    pub fn rotated_path(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let old = Self::rotated_path(&self.path);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&self.path, &old)?;
        self.file = Some(OpenOptions::new().create(true).write(true).truncate(true).open(&self.path)?);
        self.written = 0;
        Ok(())
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.written > 0 && self.written.saturating_add(len) > self.limit {
            // A failed rotation (another process holds the old file) goes on in the same file.
            if self.rotate().is_err() && self.file.is_none() {
                self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
            }
        }
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("the log file is not open"))?;
        let n = file.write(buf)?;
        self.written = self.written.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), File::flush)
    }
}

/// Sends this process's log to `dir/<file_name>` (the directory made if missing), information and
/// above, without colour codes. Once per process.
pub fn init(dir: &Path, file_name: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(file_name);
    let file = RotatingFile::open(&path, LOG_LIMIT)?;
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(Mutex::new(file)))
        .with(Targets::new().with_default(LevelFilter::INFO))
        .try_init()
        .map_err(io::Error::other)?;
    Ok(path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_full_log_is_rotated_and_one_old_file_is_kept() {
        let dir = std::env::temp_dir().join(format!("rmstsc-service-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("service.log");
        let mut log = RotatingFile::open(&path, 100).unwrap();
        log.write_all(&[b'a'; 60]).unwrap();
        log.write_all(&[b'b'; 60]).unwrap();
        assert_eq!(std::fs::read(RotatingFile::rotated_path(&path)).unwrap(), vec![b'a'; 60], "the full file moved aside");
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'b'; 60]);
        log.write_all(&[b'c'; 60]).unwrap();
        assert_eq!(std::fs::read(RotatingFile::rotated_path(&path)).unwrap(), vec![b'b'; 60], "only the last old file is kept");
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'c'; 60]);
        drop(log);
        // Reopened, it goes on from the size on disk.
        let mut log = RotatingFile::open(&path, 100).unwrap();
        log.write_all(&[b'd'; 30]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 90);
        log.write_all(&[b'e'; 30]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'e'; 30]);
        drop(log);
        let entries = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(entries, 2, "never more than two files");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
