use crate::ui_font::UiFont;

/// Segoe UI, Windows' UI font, from the Windows fonts folder. A plain file read.
pub fn read() -> Option<UiFont> {
    read_first(&[("segoeui.ttf", "Segoe UI")])
}

/// Windows' icon font: Segoe Fluent Icons (Windows 11), else Segoe MDL2 Assets (Windows 10). Both
/// put the same icons at the same code points.
pub fn read_icons() -> Option<UiFont> {
    read_first(&[("SegoeIcons.ttf", "Segoe Fluent Icons"), ("segmdl2.ttf", "Segoe MDL2 Assets")])
}

fn read_first(candidates: &[(&str, &str)]) -> Option<UiFont> {
    let windir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    let fonts = std::path::Path::new(&windir).join("Fonts");
    for (file, name) in candidates {
        let path = fonts.join(file);
        match std::fs::read(&path) {
            Ok(bytes) => return Some(UiFont { name: (*name).to_owned(), bytes }),
            Err(e) => tracing::debug!(error = %e, path = %path.display(), "font not found"),
        }
    }
    None
}
