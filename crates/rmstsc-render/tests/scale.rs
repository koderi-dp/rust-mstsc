use rmstsc_render::{ScaleMode, Viewport, viewport};

fn vp(x: f32, y: f32, width: f32, height: f32) -> Viewport {
    Viewport { x, y, width, height }
}

#[test]
fn fit_letterboxes_wide_windows() {
    assert_eq!(viewport((1000, 600), (800, 600), ScaleMode::Fit), vp(100.0, 0.0, 800.0, 600.0));
}

#[test]
fn fit_pillarboxes_tall_windows() {
    assert_eq!(viewport((800, 1000), (800, 600), ScaleMode::Fit), vp(0.0, 200.0, 800.0, 600.0));
}

#[test]
fn fit_scales_up_and_down_keeping_the_aspect_ratio() {
    assert_eq!(viewport((1600, 1200), (800, 600), ScaleMode::Fit), vp(0.0, 0.0, 1600.0, 1200.0));
    assert_eq!(viewport((400, 400), (800, 600), ScaleMode::Fit), vp(0.0, 50.0, 400.0, 300.0));
}

#[test]
fn stretch_fills_the_window() {
    assert_eq!(viewport((1000, 700), (800, 600), ScaleMode::Stretch), vp(0.0, 0.0, 1000.0, 700.0));
}

#[test]
fn native_is_centred_and_unscaled() {
    assert_eq!(viewport((1000, 800), (800, 600), ScaleMode::Native), vp(100.0, 100.0, 800.0, 600.0));
}

#[test]
fn native_falls_back_to_fit_when_the_window_is_smaller() {
    // A viewport may not extend past the window, so a larger desktop is scaled down instead.
    assert_eq!(viewport((400, 400), (800, 600), ScaleMode::Native), viewport((400, 400), (800, 600), ScaleMode::Fit));
}

#[test]
fn empty_window_or_desktop_gives_an_empty_viewport() {
    assert_eq!(viewport((0, 600), (800, 600), ScaleMode::Fit), vp(0.0, 0.0, 0.0, 0.0));
    assert_eq!(viewport((800, 600), (0, 0), ScaleMode::Fit), vp(0.0, 0.0, 0.0, 0.0));
}
