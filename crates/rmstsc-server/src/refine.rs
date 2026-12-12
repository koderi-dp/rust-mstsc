//! When areas of the screen are sent again at high quality (plan 5 task 3, "sharp text").
//!
//! While something moves, H.264 frames are encoded at [`Quality::Motion`], which keeps them small
//! and quick but blurs text. Once an area has stayed unchanged for [`STILL_AFTER`], it is sent once
//! more at [`Quality::Sharp`]. The Windows host refines in stages the same way (plan 3 task 5).
//!
//! The screen is divided into square tiles of [`TILE`] pixels. A tile becomes *coarse* when it is
//! sent at motion quality, and is *still* once no change has touched it for [`STILL_AFTER`]; still
//! coarse tiles are due for the sharp pass, after which they are sharp until the next change. So a
//! video playing in one corner does not keep text elsewhere blurred: stillness is per tile.
//!
//! This module only decides; it holds no pixels and sends nothing.

use std::time::{Duration, Instant};

use rmstsc_platform::capture::Rect;

/// Side of a tile in pixels.
pub const TILE: u32 = 64;
/// How long an area must stay unchanged before it is sent again at high quality. Shorter than the
/// usual pause between words when typing, longer than the gap between keys within a word.
pub const STILL_AFTER: Duration = Duration::from_millis(300);
/// More rectangles than this in one sharp pass are sent as their bounding box.
pub const MAX_REGIONS: usize = 64;

/// The encoder settings a frame is encoded with. Two steps: the Windows host has more, but with
/// OpenH264 every change of step costs a key frame (see `h264`), so the steps are few.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Quality {
    /// While things move: bounded size, blurred text.
    Motion,
    /// Once they stop: text as sharp as 4:2:0 colour allows.
    Sharp,
}

/// Which tiles have been sent only at motion quality, and when each last changed.
#[derive(Debug)]
pub struct Refiner {
    width: u32,
    height: u32,
    columns: u32,
    /// Per tile, row by row: `Some(when it last changed)` while it is coarse; `None` once sharp
    /// (or never sent).
    coarse_since: Vec<Option<Instant>>,
}

impl Refiner {
    /// For a desktop of `width` x `height` pixels, nothing sent yet.
    pub fn new(width: u32, height: u32) -> Self {
        let columns = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        let tiles = usize::try_from(columns * rows).unwrap_or(0);
        Self { width, height, columns, coarse_since: vec![None; tiles] }
    }

    /// `rects` were sent at motion quality at `now`: the tiles they touch are coarse and changed.
    pub fn sent_coarse(&mut self, rects: &[Rect], now: Instant) {
        for rect in rects {
            let rect = rect.clip(self.width, self.height);
            if rect.is_empty() {
                continue;
            }
            for row in rect.y / TILE..rect.bottom().div_ceil(TILE) {
                for column in rect.x / TILE..rect.right().div_ceil(TILE) {
                    if let Some(tile) = self.tile_mut(column, row) {
                        *tile = Some(now);
                    }
                }
            }
        }
    }

    /// Whether any tile is coarse (due now or later).
    pub fn any_coarse(&self) -> bool {
        self.coarse_since.iter().any(Option::is_some)
    }

    /// The areas due for the sharp pass at `now` (coarse tiles unchanged for [`STILL_AFTER`]),
    /// which count as sharp from now on. Adjacent tiles come as one rectangle; with more than
    /// [`MAX_REGIONS`] rectangles, their bounding box comes instead (it may include tiles that
    /// are not due: sending those at high quality is harmless, and they stay coarse).
    pub fn take_still(&mut self, now: Instant) -> Vec<Rect> {
        let due = |since: &Option<Instant>| since.is_some_and(|t| now.saturating_duration_since(t) >= STILL_AFTER);
        // Runs of due tiles in each tile row, as (first column, end column) per row.
        let mut rects: Vec<Rect> = Vec::new();
        // Rectangles still open for growing downwards: those that ended on the previous row.
        let mut open: Vec<usize> = Vec::new();
        for (row, tiles) in self.coarse_since.chunks_mut(usize::try_from(self.columns).unwrap_or(1).max(1)).enumerate() {
            let row = u32::try_from(row).unwrap_or(u32::MAX);
            let mut runs = Vec::new();
            let mut column = 0;
            while column < tiles.len() {
                if due(&tiles[column]) {
                    let start = column;
                    while column < tiles.len() && due(&tiles[column]) {
                        tiles[column] = None;
                        column += 1;
                    }
                    runs.push((start, column));
                } else {
                    column += 1;
                }
            }
            let mut still_open = Vec::new();
            for (start, end) in runs {
                let (x, right) = (tile_edge(start), tile_edge(end).min(self.width));
                let (y, bottom) = (row * TILE, ((row + 1) * TILE).min(self.height));
                // A run with the same columns as one that ended on the row above extends it.
                match open.iter().copied().find(|&i| rects[i].x == x && rects[i].right() == right) {
                    Some(i) => {
                        rects[i].height = bottom - rects[i].y;
                        still_open.push(i);
                    }
                    None => {
                        rects.push(Rect::new(x, y, right - x, bottom - y));
                        still_open.push(rects.len() - 1);
                    }
                }
            }
            open = still_open;
        }
        if rects.len() > MAX_REGIONS {
            let bounding = rects.iter().copied().reduce(|a, b| {
                let (x, y) = (a.x.min(b.x), a.y.min(b.y));
                Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
            });
            return bounding.into_iter().collect();
        }
        rects
    }

    /// When the next tile becomes due, if any is coarse.
    pub fn next_due(&self) -> Option<Instant> {
        self.coarse_since.iter().flatten().min().map(|t| *t + STILL_AFTER)
    }

    fn tile_mut(&mut self, column: u32, row: u32) -> Option<&mut Option<Instant>> {
        if column >= self.columns {
            return None;
        }
        let index = usize::try_from(row * self.columns + column).ok()?;
        self.coarse_since.get_mut(index)
    }
}

fn tile_edge(column: usize) -> u32 {
    u32::try_from(column).unwrap_or(u32::MAX / TILE) * TILE
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LATER: Duration = Duration::from_millis(1);

    #[test]
    fn nothing_is_due_before_anything_was_sent() {
        let mut refiner = Refiner::new(640, 480);
        let now = Instant::now();
        assert!(!refiner.any_coarse());
        assert_eq!(refiner.next_due(), None);
        assert!(refiner.take_still(now + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn an_area_sent_coarse_is_due_once_it_stayed_still_and_then_not_again() {
        let mut refiner = Refiner::new(640, 480);
        let start = Instant::now();
        refiner.sent_coarse(&[Rect::new(70, 10, 20, 20)], start);
        assert!(refiner.any_coarse());
        assert_eq!(refiner.next_due(), Some(start + STILL_AFTER));
        assert!(refiner.take_still(start + STILL_AFTER - LATER).is_empty(), "not yet still");
        // The whole tile it touched, not just the rectangle.
        assert_eq!(refiner.take_still(start + STILL_AFTER), vec![Rect::new(64, 0, 64, 64)]);
        assert!(!refiner.any_coarse());
        assert!(refiner.take_still(start + STILL_AFTER * 10).is_empty(), "sharp until it changes");
    }

    #[test]
    fn a_change_restarts_the_wait_and_a_change_after_the_sharp_pass_makes_it_due_again() {
        let mut refiner = Refiner::new(640, 480);
        let start = Instant::now();
        let area = [Rect::new(0, 0, 10, 10)];
        refiner.sent_coarse(&area, start);
        refiner.sent_coarse(&area, start + Duration::from_millis(200));
        assert!(refiner.take_still(start + STILL_AFTER).is_empty(), "it changed 200 ms in");
        assert_eq!(refiner.take_still(start + Duration::from_millis(200) + STILL_AFTER).len(), 1);
        refiner.sent_coarse(&area, start + Duration::from_secs(5));
        assert_eq!(refiner.take_still(start + Duration::from_secs(5) + STILL_AFTER).len(), 1);
    }

    #[test]
    fn stillness_is_per_tile_so_motion_elsewhere_does_not_hold_back_the_still_area() {
        let mut refiner = Refiner::new(640, 480);
        let start = Instant::now();
        let text = Rect::new(0, 0, 64, 64);
        let video = Rect::new(320, 320, 64, 64);
        refiner.sent_coarse(&[text, video], start);
        // The video keeps changing every 30 ms; the text does not.
        let mut now = start;
        while now < start + STILL_AFTER {
            now += Duration::from_millis(30);
            refiner.sent_coarse(&[video], now);
        }
        assert_eq!(refiner.take_still(now), vec![text], "only the text is due");
        assert!(refiner.any_coarse(), "the video stays coarse");
    }

    #[test]
    fn adjacent_tiles_come_as_one_rectangle_clipped_to_an_odd_sized_desktop() {
        // 150 x 101: the last tile column is 22 pixels wide and the last row 37 high.
        let mut refiner = Refiner::new(150, 101);
        let start = Instant::now();
        refiner.sent_coarse(&[Rect::new(0, 0, 150, 101)], start);
        assert_eq!(refiner.take_still(start + STILL_AFTER), vec![Rect::new(0, 0, 150, 101)]);

        // Two separate blocks stay two rectangles; a block over two rows is one.
        let mut refiner = Refiner::new(640, 480);
        refiner.sent_coarse(&[Rect::new(0, 0, 128, 128), Rect::new(320, 0, 10, 10)], start);
        let mut due = refiner.take_still(start + STILL_AFTER);
        due.sort_by_key(|r| (r.x, r.y));
        assert_eq!(due, vec![Rect::new(0, 0, 128, 128), Rect::new(320, 0, 64, 64)]);
    }

    #[test]
    fn rectangles_outside_the_desktop_are_ignored() {
        let mut refiner = Refiner::new(100, 100);
        refiner.sent_coarse(&[Rect::new(200, 200, 10, 10), Rect::new(0, 0, 0, 10)], Instant::now());
        assert!(!refiner.any_coarse());
    }

    #[test]
    fn too_many_rectangles_become_their_bounding_box() {
        let mut refiner = Refiner::new(2560, 1600);
        let start = Instant::now();
        // A checkerboard of single tiles: none adjacent, far more than the limit.
        let rects: Vec<Rect> = (0..25)
            .flat_map(|row| (0..40).filter(move |column| (row + column) % 2 == 0).map(move |column| (column, row)))
            .map(|(column, row)| Rect::new(column * TILE, row * TILE, 1, 1))
            .collect();
        refiner.sent_coarse(&rects, start);
        assert_eq!(refiner.take_still(start + STILL_AFTER), vec![Rect::new(0, 0, 2560, 1600)]);
    }
}
