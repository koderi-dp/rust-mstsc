use rmstsc_platform::ui_font;

#[cfg(windows)]
#[test]
fn windows_provides_its_ui_font() {
    // Segoe UI Variable (Windows 11) or Segoe UI: a TrueType/OpenType file of real size.
    let font = ui_font().expect("Windows ships Segoe UI");
    assert!(font.bytes.len() > 100_000, "suspiciously small font: {} bytes", font.bytes.len());
    let magic = &font.bytes[..4];
    assert!(matches!(magic, [0, 1, 0, 0] | b"OTTO" | b"true"), "not a TrueType/OpenType font: {magic:?}");
    assert!(font.name.to_lowercase().contains("segoe"), "{}", font.name);
}

#[cfg(not(windows))]
#[test]
fn fallback_has_no_ui_font_yet() {
    assert!(ui_font().is_none());
}

#[cfg(windows)]
#[test]
fn windows_provides_its_icon_font() {
    let font = rmstsc_platform::icon_font().expect("Windows 10 and 11 ship an icon font");
    assert!(font.bytes.len() > 100_000, "suspiciously small font: {} bytes", font.bytes.len());
    assert!(font.name.starts_with("Segoe"), "{}", font.name);
}

#[cfg(not(windows))]
#[test]
fn fallback_has_no_icon_font_yet() {
    assert!(rmstsc_platform::icon_font().is_none());
}
