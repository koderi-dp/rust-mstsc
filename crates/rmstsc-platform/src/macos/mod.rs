//! macOS implementations.

pub mod certificates;
pub mod clipboard;
pub mod credentials;
mod requests;
pub mod system_keys;

/// The program's own directory: `~/Library/Application Support/rmstsc`; `None` without an absolute
/// home directory.
pub fn support_dir() -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    home.is_absolute().then(|| home.join("Library/Application Support/rmstsc"))
}
