//! Toolbar icons: glyphs of the system icon font (Segoe Fluent Icons / Segoe MDL2 Assets, which
//! share code points), drawn in the font family `ICON_FAMILY`. Without that font (Linux for now)
//! every button falls back to its text label.

/// The egui font family the icon font is installed under.
pub const ICON_FAMILY: &str = "icons";

pub const PIN: char = '\u{E718}';
pub const UNPIN: char = '\u{E77A}';
pub const FIT: char = '\u{E9A6}';
pub const MINIMISE: char = '\u{E921}';
pub const BACK_TO_WINDOW: char = '\u{E73F}';
pub const CLOSE: char = '\u{E8BB}';

/// Every icon used, for the font check below (Windows only, where the font exists).
#[cfg(all(test, windows))]
pub const ALL: [char; 6] = [PIN, UNPIN, FIT, MINIMISE, BACK_TO_WINDOW, CLOSE];

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn every_icon_exists_in_the_windows_icon_font() {
        let font = rmstsc_platform::icon_font().expect("Windows ships an icon font");
        let face = ttf_parser::Face::parse(&font.bytes, 0).expect("the icon font parses");
        for icon in ALL {
            assert!(face.glyph_index(icon).is_some(), "{} has no glyph U+{:04X}", font.name, icon as u32);
        }
    }
}
