use rmstsc_render::{Layout, ScaleMode, Viewport, layout};

fn vp(x: f32, y: f32, width: f32, height: f32) -> Viewport {
    Viewport { x, y, width, height }
}

/// The whole `w` x `h` desktop as the source.
fn whole(w: f32, h: f32) -> Viewport {
    vp(0.0, 0.0, w, h)
}

/// Layout with the pointer in the middle of the window.
fn centred(window: (u32, u32), desktop: (u16, u16), mode: ScaleMode) -> Layout {
    layout(window, desktop, mode, (0.5, 0.5))
}

#[test]
fn fit_letterboxes_wide_windows() {
    let l = centred((1000, 600), (800, 600), ScaleMode::Fit);
    assert_eq!((l.viewport, l.source), (vp(100.0, 0.0, 800.0, 600.0), whole(800.0, 600.0)));
}

#[test]
fn fit_pillarboxes_tall_windows() {
    let l = centred((800, 1000), (800, 600), ScaleMode::Fit);
    assert_eq!(l.viewport, vp(0.0, 200.0, 800.0, 600.0));
}

#[test]
fn fit_scales_up_and_down_keeping_the_aspect_ratio() {
    assert_eq!(centred((1600, 1200), (800, 600), ScaleMode::Fit).viewport, vp(0.0, 0.0, 1600.0, 1200.0));
    let l = centred((400, 400), (800, 600), ScaleMode::Fit);
    assert_eq!((l.viewport, l.source), (vp(0.0, 50.0, 400.0, 300.0), whole(800.0, 600.0)));
}

#[test]
fn stretch_fills_the_window() {
    let l = centred((1000, 700), (800, 600), ScaleMode::Stretch);
    assert_eq!((l.viewport, l.source), (vp(0.0, 0.0, 1000.0, 700.0), whole(800.0, 600.0)));
}

#[test]
fn native_is_centred_and_unscaled_in_a_larger_window() {
    let l = centred((1000, 800), (800, 600), ScaleMode::Native);
    assert_eq!((l.viewport, l.source), (vp(100.0, 100.0, 800.0, 600.0), whole(800.0, 600.0)));
}

#[test]
fn native_shows_a_one_to_one_part_when_the_window_is_smaller() {
    // As mstsc without smart sizing: no scaling, the window shows part of the desktop.
    let l = layout((400, 300), (800, 600), ScaleMode::Native, (0.0, 0.0));
    assert_eq!((l.viewport, l.source), (vp(0.0, 0.0, 400.0, 300.0), vp(0.0, 0.0, 400.0, 300.0)));
}

#[test]
fn native_pans_with_the_pointer() {
    // The pointer's position across the window picks the part shown: at the far edge, the far
    // edge of the desktop; halfway, the middle.
    let far = layout((400, 300), (800, 600), ScaleMode::Native, (1.0, 1.0));
    assert_eq!(far.source, vp(400.0, 300.0, 400.0, 300.0));
    let middle = layout((400, 300), (800, 600), ScaleMode::Native, (0.5, 0.5));
    assert_eq!(middle.source, vp(200.0, 150.0, 400.0, 300.0));
    // Out-of-range pan values are clamped.
    assert_eq!(layout((400, 300), (800, 600), ScaleMode::Native, (7.0, -3.0)).source, vp(400.0, 0.0, 400.0, 300.0));
}

#[test]
fn native_crops_only_the_dimension_that_does_not_fit() {
    // Wide window, tall desktop: centred horizontally, panned vertically.
    let l = layout((1000, 300), (800, 600), ScaleMode::Native, (0.5, 1.0));
    assert_eq!((l.viewport, l.source), (vp(100.0, 0.0, 800.0, 300.0), vp(0.0, 300.0, 800.0, 300.0)));
}

#[test]
fn empty_window_or_desktop_gives_an_empty_viewport() {
    assert_eq!(centred((0, 600), (800, 600), ScaleMode::Fit).viewport, vp(0.0, 0.0, 0.0, 0.0));
    assert_eq!(centred((800, 600), (0, 0), ScaleMode::Native).viewport, vp(0.0, 0.0, 0.0, 0.0));
}

#[test]
fn native_is_the_default_like_mstsc() {
    assert_eq!(ScaleMode::default(), ScaleMode::Native);
}
