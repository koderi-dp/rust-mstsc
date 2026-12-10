//! Scrollbar geometry for native mode: which part of the track the thumb covers, and how a drag
//! moves the view. `pan` is the view's position from 0 (start) to 1 (end), as `rmstsc_render::layout`.

/// The thumb's (start, length) on a `track`-long track, or `None` when the whole `desktop` fits in
/// the `window` (no scrollbar).
pub fn thumb(track: f32, window: f32, desktop: f32, pan: f32) -> Option<(f32, f32)> {
    if desktop <= window || track <= 0.0 {
        return None;
    }
    let length = (track * window / desktop).max(16.0).min(track);
    Some(((track - length) * pan.clamp(0.0, 1.0), length))
}

/// The view's position after dragging the thumb by `delta` pixels.
pub fn pan_after_drag(track: f32, window: f32, desktop: f32, pan: f32, delta: f32) -> f32 {
    match thumb(track, window, desktop, pan) {
        Some((_, length)) if track > length => (pan + delta / (track - length)).clamp(0.0, 1.0),
        _ => pan,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_scrollbar_when_the_desktop_fits() {
        assert_eq!(thumb(400.0, 800.0, 800.0, 0.3), None);
        assert_eq!(thumb(400.0, 900.0, 800.0, 0.3), None);
    }

    #[test]
    fn thumb_size_and_position_follow_the_visible_part() {
        // Half of the desktop visible: the thumb is half the track; at pan 0 it starts at 0, at 1 it
        // ends at the track's end.
        assert_eq!(thumb(400.0, 400.0, 800.0, 0.0), Some((0.0, 200.0)));
        assert_eq!(thumb(400.0, 400.0, 800.0, 1.0), Some((200.0, 200.0)));
        assert_eq!(thumb(400.0, 400.0, 800.0, 0.5), Some((100.0, 200.0)));
    }

    #[test]
    fn dragging_the_thumb_moves_the_view() {
        // Track 400, thumb 200: dragging 100 px moves halfway through the scroll range.
        assert!((pan_after_drag(400.0, 400.0, 800.0, 0.0, 100.0) - 0.5).abs() < 1e-6);
        assert_eq!(pan_after_drag(400.0, 400.0, 800.0, 0.5, 1000.0), 1.0);
        assert_eq!(pan_after_drag(400.0, 400.0, 800.0, 0.5, -1000.0), 0.0);
    }
}
