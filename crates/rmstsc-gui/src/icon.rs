//! The application icon for the window (title bar, taskbar). 64 x 64 RGBA, rendered from
//! `assets/icon.svg`; the Windows executable also embeds `assets/icon.ico` (build.rs).

use winit::window::Icon;

const SIZE: u32 = 64;
const RGBA: &[u8] = include_bytes!("../assets/icon-64.rgba");

pub fn window_icon() -> Option<Icon> {
    match Icon::from_rgba(RGBA.to_vec(), SIZE, SIZE) {
        Ok(icon) => Some(icon),
        Err(e) => {
            tracing::warn!(error = %e, "the window icon cannot be used");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_asset_is_a_whole_rgba_image_and_not_empty() {
        assert_eq!(RGBA.len(), (SIZE * SIZE * 4) as usize);
        assert!(window_icon().is_some());
        // The rounded square leaves the corners transparent and fills the middle.
        assert_eq!(RGBA[3], 0, "top-left corner should be transparent");
        let middle = ((SIZE / 2 * SIZE + 6) * 4) as usize;
        assert_eq!(RGBA[middle + 3], 255, "the left edge of the square should be opaque");
    }
}
