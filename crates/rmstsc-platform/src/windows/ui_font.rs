use crate::ui_font::UiFont;

/// Segoe UI, Windows' UI font, from the Windows fonts folder. A plain file read.
pub fn read() -> Option<UiFont> {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    let path = std::path::Path::new(&windir).join("Fonts").join("segoeui.ttf");
    match std::fs::read(&path) {
        Ok(bytes) => Some(UiFont { name: "Segoe UI".to_owned(), bytes }),
        Err(e) => {
            tracing::debug!(error = %e, path = %path.display(), "Segoe UI not found; using the built-in font");
            None
        }
    }
}
