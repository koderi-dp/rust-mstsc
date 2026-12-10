use rmstsc_platform::accent_colours;

#[cfg(windows)]
#[test]
fn windows_reports_its_accent_colours() {
    // The user's accent, plus the lighter and darker shades Windows derives from it (Fluent uses
    // the lighter one in dark mode and the darker one in light mode).
    let a = accent_colours().expect("Windows always has an accent colour");
    for (name, [r, g, b]) in [("accent", a.accent), ("light", a.light), ("dark", a.dark)] {
        assert!(u16::from(r) + u16::from(g) + u16::from(b) > 0, "{name} is black");
    }
    let brightness = |[r, g, b]: [u8; 3]| u32::from(r) + u32::from(g) + u32::from(b);
    assert!(brightness(a.light) >= brightness(a.dark), "light shade darker than dark shade: {a:?}");
}

#[cfg(not(windows))]
#[test]
fn fallback_has_no_accent_colours_yet() {
    assert!(accent_colours().is_none());
}
