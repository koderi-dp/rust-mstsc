//! The shared framebuffer: every desktop update lands in it, nothing is lost however slowly the
//! window reads it, and the window learns which rectangle changed.
#![allow(clippy::unwrap_used)]

use std::num::NonZeroU16;

use ironrdp_client::rdp::DesktopUpdate;
use ironrdp_pdu::geometry::InclusiveRectangle;
use rmstsc_session::{Rect, SharedFramebuffer};

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap()
}

/// A desktop update of a `width` x `height` framebuffer, filling the inclusive rectangle
/// (left, top)..=(right, bottom) with `value`.
fn update(width: u16, height: u16, (left, top, right, bottom): (u16, u16, u16, u16), value: u32) -> DesktopUpdate {
    let count = usize::from(right - left + 1) * usize::from(bottom - top + 1);
    DesktopUpdate::new(vec![value; count], nz(width), nz(height), InclusiveRectangle { left, top, right, bottom })
        .unwrap()
}

/// Copies out (width, height, pixels, dirty) and clears the dirty rectangle.
fn take(fb: &SharedFramebuffer) -> Option<(u16, u16, Vec<u32>, Rect)> {
    fb.take_dirty(|s| (s.width, s.height, s.pixels.to_vec(), s.dirty))
}

#[test]
fn a_new_framebuffer_has_nothing_to_show() {
    let fb = SharedFramebuffer::new();
    assert!(take(&fb).is_none());
    assert_eq!(fb.generation(), 0);
}

#[test]
fn region_is_copied_into_place() {
    let fb = SharedFramebuffer::new();
    fb.apply(&update(4, 3, (0, 0, 3, 2), 0x0000_0000));
    take(&fb);
    fb.apply(&update(4, 3, (1, 1, 2, 1), 0x00AB_CDEF));
    let (w, h, pixels, dirty) = take(&fb).unwrap();
    assert_eq!((w, h), (4, 3));
    #[rustfmt::skip]
    assert_eq!(pixels, [
        0, 0,          0,          0,
        0, 0x00AB_CDEF, 0x00AB_CDEF, 0,
        0, 0,          0,          0,
    ]);
    assert_eq!(dirty, Rect { x: 1, y: 1, width: 2, height: 1 });
}

#[test]
fn dirty_rect_is_the_union_of_regions() {
    let fb = SharedFramebuffer::new();
    fb.apply(&update(10, 10, (0, 0, 9, 9), 0));
    take(&fb);
    fb.apply(&update(10, 10, (1, 2, 2, 3), 1));
    fb.apply(&update(10, 10, (6, 7, 8, 8), 2));
    let (.., dirty) = take(&fb).unwrap();
    assert_eq!(dirty, Rect { x: 1, y: 2, width: 8, height: 7 });
}

#[test]
fn take_dirty_clears_the_dirty_rect() {
    let fb = SharedFramebuffer::new();
    fb.apply(&update(4, 4, (0, 0, 3, 3), 5));
    assert!(take(&fb).is_some());
    assert!(take(&fb).is_none(), "nothing changed since the last take");
    let before = fb.generation();
    fb.apply(&update(4, 4, (0, 0, 0, 0), 6));
    assert!(fb.generation() > before);
    assert!(take(&fb).is_some());
}

#[test]
fn size_change_resets_and_marks_everything_dirty() {
    let fb = SharedFramebuffer::new();
    fb.apply(&update(4, 4, (0, 0, 3, 3), 7));
    take(&fb);
    // The server switched to a larger desktop; its first update covers only part of it.
    fb.apply(&update(6, 2, (0, 0, 1, 0), 9));
    let (w, h, pixels, dirty) = take(&fb).unwrap();
    assert_eq!((w, h), (6, 2));
    assert_eq!(pixels.len(), 12);
    assert_eq!(&pixels[..2], [9, 9]);
    assert!(pixels[2..].iter().all(|p| *p == 0), "old contents must not leak into the new size");
    assert_eq!(dirty, Rect { x: 0, y: 0, width: 6, height: 2 });
}

#[test]
fn slow_consumer_still_sees_every_region() {
    // The window reads nothing while 1000 small regions arrive; one read then covers all of them
    // with their latest pixels. With dropped notifications this is what keeps the picture right.
    let fb = SharedFramebuffer::new();
    fb.apply(&update(100, 100, (0, 0, 99, 99), 0));
    take(&fb);
    for i in 0..1000u32 {
        let x = u16::try_from(i % 100).unwrap();
        let y = u16::try_from(i / 10).unwrap();
        fb.apply(&update(100, 100, (x, y, x, y), i + 1));
    }
    let (w, _, pixels, dirty) = take(&fb).unwrap();
    for i in 0..1000u32 {
        let x = usize::try_from(i % 100).unwrap();
        let y = usize::try_from(i / 10).unwrap();
        assert_eq!(pixels[y * usize::from(w) + x], i + 1, "region {i} was lost");
    }
    assert_eq!(dirty, Rect { x: 0, y: 0, width: 100, height: 100 });
}

#[test]
fn clones_share_one_framebuffer() {
    let fb = SharedFramebuffer::new();
    let reader = fb.clone();
    fb.apply(&update(2, 2, (0, 0, 1, 1), 3));
    assert_eq!(take(&reader).unwrap().2, [3, 3, 3, 3]);
}

#[test]
fn invalidate_marks_the_whole_picture_for_a_new_display() {
    // After the window's graphics device was lost, its new texture must get every pixel again,
    // although nothing changed.
    let fb = SharedFramebuffer::new();
    fb.invalidate();
    assert!(take(&fb).is_none(), "nothing to show before the first update");
    fb.apply(&update(4, 3, (0, 0, 3, 2), 0x0011_2233));
    fb.apply(&update(4, 3, (1, 1, 2, 1), 0x00AB_CDEF));
    let (_, _, before, _) = take(&fb).unwrap();
    assert!(take(&fb).is_none());
    let generation = fb.generation();
    fb.invalidate();
    let (width, height, pixels, dirty) = take(&fb).expect("everything is dirty again");
    assert_eq!((width, height), (4, 3));
    assert_eq!(dirty, Rect { x: 0, y: 0, width: 4, height: 3 });
    assert_eq!(pixels, before, "the pixels stay as they were");
    assert_eq!(fb.generation(), generation, "no update arrived");
}
