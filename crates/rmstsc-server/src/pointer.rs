//! Pointer shapes from the screen capture as RDP pointer updates, and what to send when the
//! pointer moves, hides or changes. The pointer is never drawn into the picture: the client draws
//! its own from these updates.
//!
//! RDP pointer bitmaps are stored bottom row first (MS-RDPBCGR 2.2.9.1.1.4.4), with each row of
//! the 1-bit AND mask and of a 24-bit XOR mask padded to two bytes. The capture gives top row first.
//!
//! - Colour shapes (BGRA with alpha) become [`RGBAPointer`]s; IronRDP sends one larger than the
//!   client's colour-pointer limit as a Large Pointer Update when the client supports it.
//! - Masked-colour shapes (alpha 0 = colour, 0xFF = XOR with the screen) become [`ColorPointer`]s
//!   with an AND mask, which is exactly the AND/XOR rule RDP pointers follow.
//! - Monochrome shapes become [`ColorPointer`]s with black and white XOR pixels.

use std::sync::Mutex;
use std::time::Instant;

use ironrdp_pdu::pointer::PointerPositionAttribute;
use ironrdp_server::{ColorPointer, DisplayUpdate, RGBAPointer};
use rmstsc_platform::capture::{FrameInfo, PointerShape, PointerShapeKind};

use crate::input::PointerEcho;

/// The largest pointer RDP can carry (the Large Pointer Update's limit).
pub const MAX_SIZE: u32 = 384;

/// The pointer update for `shape`, or `None` for a shape that cannot be sent (too large, or
/// inconsistent).
pub fn pointer_update(shape: &PointerShape) -> Option<DisplayUpdate> {
    let (w, h) = (shape.width, shape.height);
    if w == 0 || h == 0 || w > MAX_SIZE || h > MAX_SIZE {
        return None;
    }
    let width = usize::try_from(w).ok()?;
    let height = usize::try_from(h).ok()?;
    let pitch = usize::try_from(shape.pitch).ok()?;
    let rows = if shape.kind == PointerShapeKind::Monochrome { 2 * height } else { height };
    let bytes_per_row = match shape.kind {
        PointerShapeKind::Monochrome => width.div_ceil(8),
        PointerShapeKind::Color | PointerShapeKind::MaskedColor => width * 4,
    };
    if pitch < bytes_per_row || shape.data.len() < pitch * (rows - 1) + bytes_per_row {
        return None;
    }
    let row = |r: usize| &shape.data[r * pitch..r * pitch + bytes_per_row];
    let hot_x = u16::try_from(shape.hot_x.min(w - 1)).ok()?;
    let hot_y = u16::try_from(shape.hot_y.min(h - 1)).ok()?;
    let (width16, height16) = (u16::try_from(w).ok()?, u16::try_from(h).ok()?);

    let and_stride = width.div_ceil(16) * 2;
    let xor_stride = (width * 3).next_multiple_of(2);
    match shape.kind {
        PointerShapeKind::Color => {
            let data = (0..height).rev().flat_map(row).copied().collect();
            Some(DisplayUpdate::RGBAPointer(RGBAPointer {
                cache_index: 0,
                width: width16,
                height: height16,
                hot_x,
                hot_y,
                data,
            }))
        }
        PointerShapeKind::MaskedColor => {
            let mut and_mask = vec![0u8; and_stride * height];
            let mut xor_mask = vec![0u8; xor_stride * height];
            for (out_row, src_row) in (0..height).rev().enumerate() {
                for (x, pixel) in row(src_row).as_chunks::<4>().0.iter().enumerate() {
                    if pixel[3] == 0xFF {
                        and_mask[out_row * and_stride + x / 8] |= 0x80 >> (x % 8);
                    }
                    xor_mask[out_row * xor_stride + x * 3..][..3].copy_from_slice(&pixel[..3]);
                }
            }
            Some(DisplayUpdate::ColorPointer(ColorPointer {
                cache_index: 0,
                width: width16,
                height: height16,
                hot_x,
                hot_y,
                and_mask,
                xor_mask,
            }))
        }
        PointerShapeKind::Monochrome => {
            let mut and_mask = vec![0u8; and_stride * height];
            let mut xor_mask = vec![0u8; xor_stride * height];
            let bit = |bits: &[u8], x: usize| bits[x / 8] & (0x80 >> (x % 8)) != 0;
            for (out_row, src_row) in (0..height).rev().enumerate() {
                let (and_bits, xor_bits) = (row(src_row), row(src_row + height));
                for x in 0..width {
                    if bit(and_bits, x) {
                        and_mask[out_row * and_stride + x / 8] |= 0x80 >> (x % 8);
                    }
                    if bit(xor_bits, x) {
                        xor_mask[out_row * xor_stride + x * 3..][..3].fill(0xFF);
                    }
                }
            }
            Some(DisplayUpdate::ColorPointer(ColorPointer {
                cache_index: 0,
                width: width16,
                height: height16,
                hot_x,
                hot_y,
                and_mask,
                xor_mask,
            }))
        }
    }
}

/// What the client was last told about the pointer.
#[derive(Debug)]
pub struct PointerTracker {
    shape: Option<DisplayUpdate>,
    hot: (u32, u32),
    visible: bool,
    /// The first position after the capture (re)starts is not sent: it would move the client's
    /// own pointer to the server's at connect.
    position_known: bool,
}

impl Default for PointerTracker {
    fn default() -> Self {
        // A client starts with its default pointer, visible.
        Self { shape: None, hot: (0, 0), visible: true, position_known: false }
    }
}

impl PointerTracker {
    /// The capture started again: the next position is a fresh start.
    pub fn restart(&mut self) {
        self.position_known = false;
    }

    /// The pointer updates for a frame's pointer changes, on a desktop of `size`.
    pub fn frame(&mut self, info: &FrameInfo, echo: &Mutex<PointerEcho>, size: (u32, u32), now: Instant) -> Vec<DisplayUpdate> {
        let mut out = Vec::new();
        if let Some(shape) = &info.pointer_shape {
            self.shape = pointer_update(shape);
            self.hot = (shape.hot_x, shape.hot_y);
            if self.visible {
                out.push(self.shape.clone().unwrap_or(DisplayUpdate::DefaultPointer));
            }
        }
        if let Some(position) = info.pointer_position {
            if !position.visible {
                if self.visible {
                    self.visible = false;
                    out.push(DisplayUpdate::HidePointer);
                }
                return out;
            }
            if !self.visible {
                self.visible = true;
                out.push(self.shape.clone().unwrap_or(DisplayUpdate::DefaultPointer));
            }
            let clamp = |v: i64, len: u32| u16::try_from(v.clamp(0, i64::from(len.max(1)) - 1)).unwrap_or(u16::MAX);
            let x = clamp(i64::from(position.x) + i64::from(self.hot.0), size.0);
            let y = clamp(i64::from(position.y) + i64::from(self.hot.1), size.1);
            let first = !self.position_known;
            self.position_known = true;
            let echo = echo.lock().map(|mut e| e.is_echo(now, x.into(), y.into())).unwrap_or(true);
            if !first && !echo {
                out.push(DisplayUpdate::PointerPosition(PointerPositionAttribute { x, y }));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use rmstsc_platform::capture::PointerPosition;

    use super::*;

    fn shape(kind: PointerShapeKind, width: u32, height: u32, pitch: u32, data: Vec<u8>) -> PointerShape {
        PointerShape { kind, width, height, pitch, hot_x: 1, hot_y: 0, data }
    }

    #[test]
    fn a_colour_shape_keeps_its_bgra_bottom_row_first() {
        // 2x2 with a padded pitch of 12 bytes.
        let data = vec![
            1, 2, 3, 4, 5, 6, 7, 8, 0xEE, 0xEE, 0xEE, 0xEE, //
            9, 10, 11, 12, 13, 14, 15, 16, 0xEE, 0xEE, 0xEE, 0xEE,
        ];
        let Some(DisplayUpdate::RGBAPointer(p)) = pointer_update(&shape(PointerShapeKind::Color, 2, 2, 12, data)) else {
            panic!("an RGBA pointer")
        };
        assert_eq!(p.data, [9, 10, 11, 12, 13, 14, 15, 16, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((p.width, p.height, p.hot_x, p.hot_y), (2, 2, 1, 0));
    }

    #[test]
    fn a_masked_colour_shape_becomes_and_and_xor_masks() {
        // One row: an opaque red pixel (mask 0) and a pixel that XORs white (mask 0xFF).
        let data = vec![0, 0, 0xFF, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        let Some(DisplayUpdate::ColorPointer(p)) = pointer_update(&shape(PointerShapeKind::MaskedColor, 2, 1, 8, data)) else {
            panic!("a colour pointer")
        };
        assert_eq!(p.and_mask, [0b0100_0000, 0], "AND set where the screen is XORed; rows padded to 2 bytes");
        assert_eq!(p.xor_mask, [0, 0, 0xFF, 0xFF, 0xFF, 0xFF], "24-bit BGR");
    }

    #[test]
    fn a_monochrome_shape_keeps_all_four_cases_and_flips_rows() {
        // 4x2, pitch 4. AND rows then XOR rows. Row 0: pixels (AND,XOR) = (0,0) black, (0,1)
        // white, (1,0) transparent, (1,1) inverted. Row 1: all transparent.
        let data = vec![
            0b0011_0000, 0, 0, 0, // AND row 0
            0b1111_0000, 0, 0, 0, // AND row 1
            0b0101_0000, 0, 0, 0, // XOR row 0
            0b0000_0000, 0, 0, 0, // XOR row 1
        ];
        let Some(DisplayUpdate::ColorPointer(p)) = pointer_update(&shape(PointerShapeKind::Monochrome, 4, 2, 4, data)) else {
            panic!("a colour pointer")
        };
        assert_eq!((p.width, p.height), (4, 2));
        assert_eq!(p.and_mask, [0b1111_0000, 0, 0b0011_0000, 0], "bottom row first");
        let xor_stride = 12;
        assert_eq!(&p.xor_mask[..xor_stride], &[0; 12], "bottom row: nothing XORed");
        assert_eq!(&p.xor_mask[xor_stride..], &[0, 0, 0, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn odd_widths_pad_both_masks() {
        let data = vec![0u8; 3 * 4];
        let Some(DisplayUpdate::ColorPointer(p)) = pointer_update(&shape(PointerShapeKind::MaskedColor, 3, 1, 12, data)) else {
            panic!("a colour pointer")
        };
        assert_eq!(p.xor_mask.len(), 10, "9 bytes padded to 10");
        assert_eq!(p.and_mask.len(), 2);
    }

    #[test]
    fn shapes_that_cannot_be_sent_are_refused() {
        assert!(pointer_update(&shape(PointerShapeKind::Color, 0, 1, 0, vec![])).is_none());
        assert!(pointer_update(&shape(PointerShapeKind::Color, 385, 1, 385 * 4, vec![0; 385 * 4])).is_none());
        assert!(pointer_update(&shape(PointerShapeKind::Color, 2, 2, 8, vec![0; 15])).is_none(), "data too short");
        assert!(pointer_update(&shape(PointerShapeKind::Color, 2, 2, 4, vec![0; 16])).is_none(), "pitch too small");
        assert!(pointer_update(&shape(PointerShapeKind::Monochrome, 8, 2, 4, vec![0; 12])).is_none(), "one mask missing");
        let big = pointer_update(&shape(PointerShapeKind::Color, 384, 384, 384 * 4, vec![0; 384 * 384 * 4]));
        assert!(matches!(big, Some(DisplayUpdate::RGBAPointer(_))), "the largest RDP pointer");
    }

    #[test]
    fn a_hot_spot_outside_the_shape_is_pulled_inside() {
        let mut s = shape(PointerShapeKind::Color, 2, 2, 8, vec![0; 16]);
        s.hot_x = 7;
        s.hot_y = 9;
        let Some(DisplayUpdate::RGBAPointer(p)) = pointer_update(&s) else { panic!("an RGBA pointer") };
        assert_eq!((p.hot_x, p.hot_y), (1, 1));
    }

    fn frame(shape: Option<PointerShape>, position: Option<(i32, i32, bool)>) -> FrameInfo {
        FrameInfo {
            pointer_shape: shape,
            pointer_position: position.map(|(x, y, visible)| PointerPosition { x, y, visible }),
            ..FrameInfo::default()
        }
    }

    #[test]
    fn positions_are_hot_spots_sent_except_echoes_and_the_first() {
        let echo = Mutex::new(PointerEcho::default());
        let now = Instant::now();
        let mut tracker = PointerTracker::default();
        let mut s = shape(PointerShapeKind::Color, 2, 2, 8, vec![0; 16]);
        s.hot_x = 1;
        s.hot_y = 1;
        let first = tracker.frame(&frame(Some(s), Some((10, 20, true))), &echo, (100, 100), now);
        assert_eq!(first.len(), 1, "the shape, but not the first position: {first:?}");
        assert!(matches!(first[0], DisplayUpdate::RGBAPointer(_)));

        let moved = tracker.frame(&frame(None, Some((30, 40, true))), &echo, (100, 100), now);
        assert!(
            matches!(moved[..], [DisplayUpdate::PointerPosition(PointerPositionAttribute { x: 31, y: 41 })]),
            "{moved:?}"
        );

        echo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).injected(now, 51, 61);
        let echoed = tracker.frame(&frame(None, Some((50, 60, true))), &echo, (100, 100), now);
        assert!(echoed.is_empty(), "the client's own move: {echoed:?}");

        let clamped = tracker.frame(&frame(None, Some((-5, 200, true))), &echo, (100, 100), now);
        assert!(matches!(clamped[..], [DisplayUpdate::PointerPosition(PointerPositionAttribute { x: 0, y: 99 })]), "{clamped:?}");
    }

    #[test]
    fn hiding_and_showing_send_hide_then_the_shape_again() {
        let echo = Mutex::new(PointerEcho::default());
        let now = Instant::now();
        let mut tracker = PointerTracker::default();
        tracker.frame(&frame(Some(shape(PointerShapeKind::Color, 2, 2, 8, vec![0; 16])), Some((1, 1, true))), &echo, (100, 100), now);
        let hidden = tracker.frame(&frame(None, Some((0, 0, false))), &echo, (100, 100), now);
        assert!(matches!(hidden[..], [DisplayUpdate::HidePointer]), "{hidden:?}");
        assert!(tracker.frame(&frame(None, Some((0, 0, false))), &echo, (100, 100), now).is_empty(), "hidden once");
        let shown = tracker.frame(&frame(None, Some((5, 5, true))), &echo, (100, 100), now);
        assert!(matches!(shown[..], [DisplayUpdate::RGBAPointer(_), DisplayUpdate::PointerPosition(_)]), "{shown:?}");
    }

    #[test]
    fn a_shape_that_cannot_be_sent_falls_back_to_the_default_pointer() {
        let echo = Mutex::new(PointerEcho::default());
        let mut tracker = PointerTracker::default();
        let out = tracker.frame(&frame(Some(shape(PointerShapeKind::Color, 500, 500, 2000, vec![])), None), &echo, (100, 100), Instant::now());
        assert!(matches!(out[..], [DisplayUpdate::DefaultPointer]), "{out:?}");
    }
}
