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
//! **Small changes stay sharp** ([`Policy`], 2026-12-12). With OpenH264 each change of step is a
//! key frame of the whole picture, so a blinking text cursor on a still desktop cost a motion key
//! frame on every blink and a sharp one 300 ms later, forever (measured on a 2560 x 1600 host: 451
//! key frames in 486, 280 KiB/s for an idle desktop). Now only *real motion* enters the motion
//! step: [`MOTION_SHARE`] of the desktop's 16-pixel blocks changed within [`STILL_AFTER`], with no
//! single frame counting for more than half of that, so one large change (a window opening, a
//! switch of application) is sent sharp too. Every other change is sent at once at the step the
//! stream is in, as an ordinary frame: sharp on a still, sharp picture. Leaving the motion step
//! (the sharp pass, a key frame) waits until the changes have calmed down to [`CALM_SHARE`] of the
//! desktop, but not longer than [`MAX_HOLD`] after an area became due; the gap between the two
//! shares keeps the stream from flipping between steps around one threshold.
//!
//! Measured on the Snapdragon laptop (release, OpenH264 without assembly, 2560 x 1600 of its own
//! screen; `h264::tests::small_change_cost`): an ordinary sharp frame costs about 31 ms and 1.7 KB
//! for a 2 x 20 cursor, 32 ms and 2.8 KB for a 200 x 40 clock, 60 to 77 ms and 18 to 27 KB for a
//! 400 x 300 tooltip, 96 ms and 63 KB for a quarter of the screen, against 66 ms and 195 KB for a
//! motion key frame plus 67 ms and 320 KB for the sharp one after it. A motion frame of the same
//! area is about half the bytes of a sharp one and not faster, so a change is worth the two key
//! frames only when it goes on: as when scrolling, dragging a window or playing a video.
//!
//! **Sharp only once shown** (plan 7, frames on streams of their own): there the client reports
//! every frame, and an area sent sharp counts as sharp only once the client reports that frame
//! shown. Until then it is *awaited*: not due again by itself, so nothing is sent twice while the
//! report is on its way. A frame reported dropped makes its areas due at once; areas still awaited
//! [`ACK_WAIT`] after their frame are due again with the next change (the next frame sent).
//!
//! **Time not looked at is not stillness** (2026-12-19, frames on streams of their own): while the
//! client has no room for a frame the screen is not looked at, so nothing is known to be still.
//! That time is left out ([`Policy::not_looking`], [`Policy::looking`]): what changed before it
//! counts as changed that much later. Otherwise, where a sharp frame takes longer than
//! [`STILL_AFTER`] to get through, each change of a screen that keeps changing looks like a single
//! one and goes sharp again (measured on a 2560 x 1600 host: 2.2 MB a frame, one frame a second).
//!
//! This module only decides; it holds no pixels and sends nothing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rmstsc_platform::capture::Rect;

/// Side of a tile in pixels.
pub const TILE: u32 = 64;
/// How long an area must stay unchanged before it is sent again at high quality. Shorter than the
/// usual pause between words when typing, longer than the gap between keys within a word.
pub const STILL_AFTER: Duration = Duration::from_millis(300);
/// More rectangles than this in one sharp pass are sent as their bounding box.
pub const MAX_REGIONS: usize = 64;
/// How long an area sent sharp waits for its frame's report before the next change sends it
/// sharp again.
pub const ACK_WAIT: Duration = Duration::from_secs(1);

/// A tile sent sharp in a frame whose report has not come yet.
#[derive(Clone, Copy, Debug)]
struct Awaited {
    frame: u64,
    sent: Instant,
}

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
    /// Per tile: sent sharp in a frame not reported yet.
    awaited: Vec<Option<Awaited>>,
    /// The tiles the last [`Refiner::take_still`] took.
    taken: Vec<usize>,
}

impl Refiner {
    /// For a desktop of `width` x `height` pixels, nothing sent yet.
    pub fn new(width: u32, height: u32) -> Self {
        let columns = width.div_ceil(TILE);
        let rows = height.div_ceil(TILE);
        let tiles = usize::try_from(columns * rows).unwrap_or(0);
        Self { width, height, columns, coarse_since: vec![None; tiles], awaited: vec![None; tiles], taken: Vec::new() }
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
                    if let Some(index) = self.index(column, row) {
                        self.coarse_since[index] = Some(now);
                        self.awaited[index] = None;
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
        self.taken.clear();
        let per_row = usize::try_from(self.columns).unwrap_or(1).max(1);
        for (row, tiles) in self.coarse_since.chunks_mut(per_row).enumerate() {
            let first = row * per_row;
            let row = u32::try_from(row).unwrap_or(u32::MAX);
            let mut runs = Vec::new();
            let mut column = 0;
            while column < tiles.len() {
                if due(&tiles[column]) {
                    let start = column;
                    while column < tiles.len() && due(&tiles[column]) {
                        tiles[column] = None;
                        self.taken.push(first + column);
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

    /// `rects` were sent at sharp quality: the tiles they cover entirely are sharp. A tile they
    /// cover in part keeps its state (the rest of it is as coarse as it was).
    pub fn sent_sharp(&mut self, rects: &[Rect]) {
        self.sent_sharp_in(rects, None);
    }

    /// Like [`Refiner::sent_sharp`], but the coarse tiles it covers are awaited in `frame` (see
    /// the module's notes) instead of sharp at once.
    fn sent_sharp_in(&mut self, rects: &[Rect], frame: Option<Awaited>) {
        for rect in rects {
            let rect = rect.clip(self.width, self.height);
            if rect.is_empty() {
                continue;
            }
            for row in rect.y.div_ceil(TILE)..rect.bottom().div_ceil(TILE) {
                for column in rect.x.div_ceil(TILE)..rect.right().div_ceil(TILE) {
                    let (right, bottom) = (((column + 1) * TILE).min(self.width), ((row + 1) * TILE).min(self.height));
                    if right <= rect.right()
                        && bottom <= rect.bottom()
                        && let Some(index) = self.index(column, row)
                    {
                        if let Some(frame) = frame
                            && self.coarse_since[index].is_some()
                        {
                            self.awaited[index] = Some(frame);
                        }
                        self.coarse_since[index] = None;
                    }
                }
            }
        }
    }

    /// The tiles the last [`Refiner::take_still`] took are awaited in `frame`.
    fn await_taken(&mut self, frame: Awaited) {
        for &index in &self.taken {
            if let Some(slot) = self.awaited.get_mut(index) {
                *slot = Some(frame);
            }
        }
    }

    /// The client reported `frame` shown (its tiles are sharp) or dropped (due at `now`).
    fn reported(&mut self, frame: u64, shown: bool, now: Instant) {
        let due_now = now.checked_sub(STILL_AFTER).unwrap_or(now);
        for (awaited, coarse) in self.awaited.iter_mut().zip(&mut self.coarse_since) {
            if awaited.is_some_and(|a| a.frame == frame) {
                *awaited = None;
                if !shown {
                    *coarse = Some(due_now);
                }
            }
        }
    }

    /// Tiles awaited for [`ACK_WAIT`] or more at `now` are coarse again, as of their frame.
    fn expire(&mut self, now: Instant) {
        for (awaited, coarse) in self.awaited.iter_mut().zip(&mut self.coarse_since) {
            if let Some(a) = *awaited
                && now.saturating_duration_since(a.sent) >= ACK_WAIT
            {
                *awaited = None;
                *coarse = Some(a.sent);
            }
        }
    }

    /// The time from `since` to `now` is left out: what changed before it, changed that much later.
    fn leave_out(&mut self, since: Instant, now: Instant) {
        let unseen = now.saturating_duration_since(since);
        for at in self.coarse_since.iter_mut().flatten().filter(|at| **at <= since) {
            *at += unseen;
        }
    }

    fn index(&self, column: u32, row: u32) -> Option<usize> {
        if column >= self.columns {
            return None;
        }
        let index = usize::try_from(row * self.columns + column).ok()?;
        (index < self.coarse_since.len()).then_some(index)
    }
}

fn tile_edge(column: usize) -> u32 {
    u32::try_from(column).unwrap_or(u32::MAX / TILE) * TILE
}

/// Side of the blocks changes are counted in: an H.264 macroblock.
pub const BLOCK: u32 = 16;
/// Changes count as motion once this share of the desktop's blocks (1 in 4) changed within
/// [`STILL_AFTER`]. A frame counts for at most half of it.
pub const MOTION_SHARE: u64 = 4;
/// In the motion step, the sharp pass waits until less than this share of the desktop's blocks (1
/// in 16) changed within [`STILL_AFTER`].
pub const CALM_SHARE: u64 = 16;
/// The sharp pass waits for calm at most this long after an area became due, so that a video in
/// one corner does not keep text elsewhere blurred.
pub const MAX_HOLD: Duration = Duration::from_secs(1);

/// The step of each frame and when the sharp pass runs. Pure: it is told what was sent, and when.
#[derive(Debug)]
pub struct Policy {
    tiles: Refiner,
    width: u32,
    height: u32,
    motion_blocks: u64,
    calm_blocks: u64,
    /// The step of the last frame sent; `None` before the first.
    step: Option<Quality>,
    /// Blocks changed per frame (at most half of `motion_blocks` each), oldest first.
    recent: VecDeque<(Instant, u64)>,
    /// Areas count as sharp only once their frame is reported shown.
    acknowledging: bool,
    /// Since when the screen is not looked at.
    unseen_since: Option<Instant>,
}

impl Policy {
    /// For a desktop of `width` x `height` pixels, nothing sent yet.
    pub fn new(width: u32, height: u32) -> Self {
        let blocks = u64::from(width.div_ceil(BLOCK)) * u64::from(height.div_ceil(BLOCK));
        Self {
            tiles: Refiner::new(width, height),
            width,
            height,
            motion_blocks: (blocks / MOTION_SHARE).max(2),
            calm_blocks: (blocks / CALM_SHARE).max(1),
            step: None,
            recent: VecDeque::new(),
            acknowledging: false,
            unseen_since: None,
        }
    }

    /// The step of the last frame sent.
    pub fn step(&self) -> Option<Quality> {
        self.step
    }

    /// The step for a frame carrying `rects`, which changed at `now`. `key`: the frame is a key
    /// frame anyway (the whole picture again, for a new surface or a redraw); its rectangles are
    /// then not a change on the screen and are not counted.
    ///
    /// Motion while the changes are real motion (see the module's notes) or while the stream is in
    /// the motion step (it stays there, without a key frame, until the sharp pass); sharp otherwise.
    /// A key frame is sharp unless the screen is moving: it costs a key frame either way, and a
    /// sharp one needs no sharp pass after it.
    pub fn frame(&mut self, rects: &[Rect], key: bool, now: Instant) -> Quality {
        self.forget(now);
        if !key {
            let blocks = rects.iter().map(|r| blocks(r.clip(self.width, self.height))).sum::<u64>();
            self.recent.push_back((now, blocks.min(self.motion_blocks / 2)));
        }
        let moving = self.moving(now);
        if moving || (!key && self.step == Some(Quality::Motion)) { Quality::Motion } else { Quality::Sharp }
    }

    /// A frame with `rects` as its regions was sent at `quality` at `now`.
    pub fn sent(&mut self, rects: &[Rect], quality: Quality, now: Instant) {
        self.sent_numbered(rects, quality, now, None);
    }

    /// When the sharp pass may run, if any area is coarse. In the sharp step that is as soon as an
    /// area is due (the pass is then an ordinary frame); in the motion step it is also once the
    /// changes have calmed down, or [`MAX_HOLD`] after the area became due.
    pub fn sharp_at(&self, now: Instant) -> Option<Instant> {
        let due = self.tiles.next_due()?;
        if self.step == Some(Quality::Sharp) {
            return Some(due);
        }
        Some(due.max(self.calm_at(now)).min(due + MAX_HOLD))
    }

    /// The areas for the sharp pass at `now` (see [`Refiner::take_still`]). Send them with
    /// [`Policy::sharp_sent`], or give them back with [`Policy::sharp_failed`].
    pub fn take_sharp(&mut self, now: Instant) -> Vec<Rect> {
        self.tiles.take_still(now)
    }

    /// The sharp pass was sent.
    pub fn sharp_sent(&mut self) {
        self.step = Some(Quality::Sharp);
    }


    /// Areas count as sharp only once the client reports the frame that made them sharp shown
    /// (frames on streams of their own).
    pub fn wait_for_acknowledgements(&mut self) {
        self.acknowledging = true;
    }

    /// A frame numbered `number` (on a carrier that numbers its frames) with `rects` as its
    /// regions was sent at `quality` at `now`. Areas whose sharp frame went unreported for
    /// [`ACK_WAIT`] are due again from now on.
    pub fn sent_numbered(&mut self, rects: &[Rect], quality: Quality, now: Instant, number: Option<u64>) {
        let awaited = number.filter(|_| self.acknowledging).map(|frame| Awaited { frame, sent: now });
        if self.acknowledging {
            self.tiles.expire(now);
        }
        self.step = Some(quality);
        match quality {
            Quality::Motion => self.tiles.sent_coarse(rects, now),
            Quality::Sharp => self.tiles.sent_sharp_in(rects, awaited),
        }
    }

    /// The sharp pass was sent as the frame numbered `number` at `now`.
    pub fn sharp_sent_numbered(&mut self, number: Option<u64>, now: Instant) {
        self.step = Some(Quality::Sharp);
        if let Some(frame) = number.filter(|_| self.acknowledging) {
            self.tiles.await_taken(Awaited { frame, sent: now });
        }
    }

    /// The client reported the frame numbered `number` shown, or dropped, at `now`.
    pub fn reported(&mut self, number: u64, shown: bool, now: Instant) {
        self.tiles.reported(number, shown, now);
    }

    /// The sharp pass of `rects` could not be sent: they are coarse again, due after a new wait.
    pub fn sharp_failed(&mut self, rects: &[Rect], now: Instant) {
        self.tiles.sent_coarse(rects, now);
    }

    /// The screen is not looked at from `now` on (the client has no room for a frame), until
    /// [`Policy::looking`]. Told again meanwhile, the first time counts.
    pub fn not_looking(&mut self, now: Instant) {
        self.unseen_since.get_or_insert(now);
    }

    /// The screen is looked at from `now` on: the time it was not is left out (see the module's
    /// notes).
    pub fn looking(&mut self, now: Instant) {
        let Some(since) = self.unseen_since.take() else { return };
        let unseen = now.saturating_duration_since(since);
        for (at, _) in &mut self.recent {
            *at += unseen;
        }
        self.tiles.leave_out(since, now);
    }

    fn forget(&mut self, now: Instant) {
        while self.recent.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) >= STILL_AFTER) {
            self.recent.pop_front();
        }
    }

    /// The frames within [`STILL_AFTER`] of `now`.
    fn alive(&self, now: Instant) -> impl Iterator<Item = &(Instant, u64)> {
        self.recent.iter().filter(move |(at, _)| now.saturating_duration_since(*at) < STILL_AFTER)
    }

    /// Real motion: many blocks changed lately, or, once in the motion step, not yet few.
    fn moving(&self, now: Instant) -> bool {
        let changed: u64 = self.alive(now).map(|(_, b)| b).sum();
        changed >= self.motion_blocks || (self.step == Some(Quality::Motion) && changed >= self.calm_blocks)
    }

    /// When fewer than the calm share of blocks will have changed within [`STILL_AFTER`], if
    /// nothing more changes: `now` if that is already so.
    fn calm_at(&self, now: Instant) -> Instant {
        let mut changed: u64 = self.alive(now).map(|(_, b)| b).sum();
        let mut at = now;
        for (when, b) in self.alive(now) {
            if changed < self.calm_blocks {
                break;
            }
            changed -= b;
            at = *when + STILL_AFTER;
        }
        at
    }
}

/// The 16-pixel blocks `rect` touches.
fn blocks(rect: Rect) -> u64 {
    if rect.is_empty() {
        return 0;
    }
    let columns = rect.right().div_ceil(BLOCK) - rect.x / BLOCK;
    let rows = rect.bottom().div_ceil(BLOCK) - rect.y / BLOCK;
    u64::from(columns) * u64::from(rows)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LATER: Duration = Duration::from_millis(1);

    /// Real motion over the whole desktop, then stillness: the sharp pass is sent as frame 10,
    /// and acknowledged or not. Then, much later, a small change elsewhere (frame 11).
    #[test]
    fn an_area_is_sharp_only_after_its_sharp_frame_is_acknowledged() {
        for acknowledged in [false, true] {
            let mut policy = Policy::new(640, 480);
            policy.wait_for_acknowledgements();
            let whole = [Rect::new(0, 0, 640, 480)];
            let start = Instant::now();
            let mut now = start;
            for number in 1..=5 {
                let quality = policy.frame(&whole, false, now);
                policy.sent_numbered(&whole, quality, now, Some(number));
                policy.reported(number, true, now);
                now += Duration::from_millis(16);
            }
            assert_eq!(policy.step(), Some(Quality::Motion), "the motion step");
            let due = policy.sharp_at(now).unwrap();
            let sharp = policy.take_sharp(due);
            assert!(!sharp.is_empty());
            policy.sharp_sent_numbered(Some(10), due);
            if acknowledged {
                policy.reported(10, true, due + Duration::from_millis(5));
            }
            let later = due + Duration::from_secs(3);
            assert_eq!(policy.sharp_at(later), None, "acknowledged {acknowledged}: nothing more is due while nothing changes");
            // The next change: a cursor, sent sharp as an ordinary frame.
            let cursor = [Rect::new(600, 440, 2, 20)];
            let quality = policy.frame(&cursor, false, later);
            assert_eq!(quality, Quality::Sharp);
            policy.sent_numbered(&cursor, quality, later, Some(11));
            policy.reported(11, true, later);
            if acknowledged {
                assert_eq!(policy.sharp_at(later), None, "the acknowledged sharp pass is not sent again");
            } else {
                let due = policy.sharp_at(later).expect("the unacknowledged area is due again");
                assert!(due <= later + STILL_AFTER);
                assert_eq!(policy.take_sharp(due), sharp, "the same areas, sent sharp again");
            }
        }
    }

    #[test]
    fn a_sharp_frame_reported_dropped_is_due_again() {
        let mut policy = Policy::new(640, 480);
        policy.wait_for_acknowledgements();
        let start = Instant::now();
        let area = [Rect::new(0, 0, 64, 64)];
        policy.tiles.sent_coarse(&area, start);
        let due = policy.sharp_at(start).unwrap();
        assert_eq!(policy.take_sharp(due), area.to_vec());
        policy.sharp_sent_numbered(Some(1), due);
        assert_eq!(policy.sharp_at(due), None, "awaited, not due");
        policy.reported(1, false, due + LATER);
        assert_eq!(policy.take_sharp(policy.sharp_at(due + LATER).unwrap()), area.to_vec(), "dropped: due again");
    }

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

    #[test]
    fn a_sharp_frame_makes_only_the_tiles_it_covers_entirely_sharp() {
        let mut refiner = Refiner::new(640, 480);
        let start = Instant::now();
        refiner.sent_coarse(&[Rect::new(0, 0, 640, 480)], start);
        // Covers tile (1, 0) entirely and (0, 0) and (2, 0) in part.
        refiner.sent_sharp(&[Rect::new(32, 0, 140, 64)]);
        let mut due = refiner.take_still(start + STILL_AFTER);
        due.sort_by_key(|r| (r.y, r.x));
        assert_eq!(due[..2], [Rect::new(0, 0, 64, 64), Rect::new(128, 0, 512, 64)], "{due:?}");
    }

    /// What the stream would do: each frame at the policy's step, and the sharp pass when due.
    /// Counts the frames that change step (each a key frame with OpenH264).
    struct Stream {
        policy: Policy,
        frames: Vec<Quality>,
        passes: Vec<Instant>,
        step_changes: usize,
    }

    impl Stream {
        fn new(width: u32, height: u32, start: Instant) -> Self {
            let mut stream = Self { policy: Policy::new(width, height), frames: Vec::new(), passes: Vec::new(), step_changes: 0 };
            // The first frame: the whole picture, a key frame anyway.
            let whole = [Rect::new(0, 0, width, height)];
            let quality = stream.policy.frame(&whole, true, start);
            assert_eq!(quality, Quality::Sharp, "a still desktop starts sharp");
            stream.policy.sent(&whole, quality, start);
            stream
        }

        fn change(&mut self, rects: &[Rect], now: Instant) -> Quality {
            self.pass_if_due(now);
            let before = self.policy.step();
            let quality = self.policy.frame(rects, false, now);
            self.policy.sent(rects, quality, now);
            self.step_changes += usize::from(before != Some(quality));
            self.frames.push(quality);
            quality
        }

        fn pass_if_due(&mut self, now: Instant) {
            while let Some(at) = self.policy.sharp_at(now).filter(|at| *at <= now) {
                let before = self.policy.step();
                assert!(!self.policy.take_sharp(at).is_empty(), "a pass that is due has areas");
                self.policy.sharp_sent();
                self.step_changes += usize::from(before != Some(Quality::Sharp));
                self.passes.push(at);
            }
        }
    }

    const CURSOR: Rect = Rect { x: 1000, y: 650, width: 2, height: 20 };
    const FRAME: Duration = Duration::from_millis(33);

    #[test]
    fn a_blinking_cursor_on_a_still_sharp_picture_stays_sharp_without_a_key_frame() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        // Windows blinks the cursor every 530 ms; a minute of it.
        for blink in 1..=113u32 {
            assert_eq!(stream.change(&[CURSOR], start + Duration::from_millis(530) * blink), Quality::Sharp);
        }
        assert_eq!(stream.step_changes, 0, "no change of step: no key frame");
        assert!(stream.passes.is_empty(), "nothing to sharpen: it was sent sharp");
        assert_eq!(stream.policy.sharp_at(start + Duration::from_secs(60)), None);
    }

    #[test]
    fn typing_a_spinner_a_clock_and_a_tooltip_stay_sharp() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        let mut now = start;
        // Typing: a 10 x 16 character every 100 ms along a line, for 5 s.
        for i in 0..50 {
            now += Duration::from_millis(100);
            stream.change(&[Rect::new(100 + i * 10, 300, 10, 16)], now);
        }
        // A 32 x 32 spinner at 30 frames a second for 5 s, with a clock ticking each second.
        for i in 0..150u32 {
            now += FRAME;
            let mut rects = vec![Rect::new(1200, 800, 32, 32)];
            if i % 30 == 0 {
                rects.push(Rect::new(2300, 1550, 200, 40));
            }
            stream.change(&rects, now);
        }
        // A 400 x 300 tooltip fading in over 4 frames.
        for _ in 0..4 {
            now += FRAME;
            stream.change(&[Rect::new(800, 500, 400, 300)], now);
        }
        assert!(stream.frames.iter().all(|q| *q == Quality::Sharp));
        assert_eq!(stream.step_changes, 0);
    }

    #[test]
    fn one_large_change_is_sent_sharp_but_sustained_large_changes_go_to_motion_and_sharpen_after_they_stop() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        let whole = [Rect::new(0, 0, 2560, 1600)];
        // One frame of the whole screen (switching application): sharp, no key frame.
        let mut now = start + Duration::from_secs(1);
        assert_eq!(stream.change(&whole, now), Quality::Sharp);
        // Scrolling for 2 s: motion from the second frame on, and no sharp pass meanwhile.
        now += Duration::from_secs(1);
        for _ in 0..60 {
            now += FRAME;
            stream.change(&whole, now);
        }
        assert_eq!(stream.frames[1], Quality::Sharp, "one frame is not yet motion");
        assert!(stream.frames[2..].iter().all(|q| *q == Quality::Motion), "{:?}", stream.frames);
        assert_eq!(stream.step_changes, 1);
        assert!(stream.passes.is_empty());
        // It stops: the sharp pass 300 ms after the last change, then nothing more.
        let stopped = now;
        assert_eq!(stream.policy.sharp_at(stopped + FRAME), Some(stopped + STILL_AFTER));
        stream.pass_if_due(stopped + STILL_AFTER - LATER);
        assert!(stream.passes.is_empty());
        stream.pass_if_due(stopped + STILL_AFTER);
        assert_eq!(stream.passes, vec![stopped + STILL_AFTER]);
        assert_eq!(stream.policy.step(), Some(Quality::Sharp));
        assert_eq!(stream.step_changes, 2, "into motion once and out once");
        assert_eq!(stream.policy.sharp_at(stopped + Duration::from_secs(10)), None);
    }

    /// A change sent on a slow link: the client has room again only `busy` after the frame, and the
    /// screen is not looked at until then. Returns the frame's step and when there is room.
    fn slow_change(stream: &mut Stream, rects: &[Rect], now: Instant, busy: Duration) -> (Quality, Instant) {
        let quality = stream.change(rects, now);
        stream.policy.not_looking(now + LATER);
        // Refused again and again while there is no room.
        stream.policy.not_looking(now + busy / 2);
        stream.policy.looking(now + busy);
        (quality, now + busy)
    }

    const WHOLE: [Rect; 1] = [Rect { x: 0, y: 0, width: 2560, height: 1600 }];

    #[test]
    fn large_changes_a_second_apart_are_motion_when_the_screen_was_not_looked_at_in_between() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        let mut now = start + Duration::from_secs(1);
        for _ in 0..20 {
            // The next change is there as soon as the screen is looked at again.
            now = slow_change(&mut stream, &WHOLE, now, Duration::from_secs(1)).1 + LATER;
        }
        assert_eq!(stream.frames[0], Quality::Sharp, "one frame is not yet motion");
        assert!(stream.frames[1..].iter().all(|q| *q == Quality::Motion), "{:?}", stream.frames);
        assert!(stream.passes.is_empty(), "no sharp pass while the changes go on: {} passes", stream.passes.len());
        // It stops: the sharp pass once the screen was looked at for 300 ms without a change, once.
        assert_eq!(stream.policy.sharp_at(now), Some(now - LATER - LATER + STILL_AFTER), "{:?} after the last look began", STILL_AFTER);
        stream.pass_if_due(now + STILL_AFTER);
        assert_eq!(stream.passes.len(), 1);
        assert_eq!(stream.policy.step(), Some(Quality::Sharp));
        // That pass takes long too: nothing more follows it while the screen is still.
        stream.policy.not_looking(now + STILL_AFTER + LATER);
        stream.policy.looking(now + Duration::from_secs(5));
        assert_eq!(stream.policy.sharp_at(now + Duration::from_secs(5)), None);
        // And when the changes go on after it, the second one is motion again.
        now += Duration::from_secs(6);
        now = slow_change(&mut stream, &WHOLE, now, Duration::from_secs(1)).1 + LATER;
        assert_eq!(slow_change(&mut stream, &WHOLE, now, Duration::from_secs(1)).0, Quality::Motion);
    }

    #[test]
    fn small_changes_and_single_large_ones_stay_sharp_on_a_slow_link() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        let mut now = start + Duration::from_secs(1);
        // Typing, each character's frame taking 200 ms to get through.
        for i in 0..50 {
            now = slow_change(&mut stream, &[Rect::new(100 + i * 10, 300, 10, 16)], now, Duration::from_millis(200)).1 + LATER;
        }
        // A window opens, its sharp frame takes a second; typing follows at once, then another
        // window once the screen was looked at for a while.
        for _ in 0..3 {
            now = slow_change(&mut stream, &WHOLE, now, Duration::from_secs(1)).1 + LATER;
            now = slow_change(&mut stream, &[CURSOR], now, Duration::from_millis(50)).1 + STILL_AFTER;
        }
        assert!(stream.frames.iter().all(|q| *q == Quality::Sharp), "{:?}", stream.frames);
        assert_eq!(stream.step_changes, 0);
        assert!(stream.passes.is_empty());
    }

    #[test]
    fn a_blink_right_after_motion_neither_changes_step_nor_holds_back_the_sharp_pass() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        let mut now = start;
        for _ in 0..30 {
            now += FRAME;
            stream.change(&[Rect::new(0, 0, 2560, 1600)], now);
        }
        assert_eq!(stream.policy.step(), Some(Quality::Motion));
        let stopped = now;
        let changes = stream.step_changes;
        // The cursor blinks 100 ms after the scroll stopped: sent in the step the stream is in.
        assert_eq!(stream.change(&[CURSOR], stopped + Duration::from_millis(100)), Quality::Motion);
        assert_eq!(stream.step_changes, changes, "the blink is no change of step");
        // The rest is sharpened when it would have been without the blink.
        assert_eq!(stream.policy.sharp_at(stopped + Duration::from_millis(100)), Some(stopped + STILL_AFTER));
        let rest = stream.policy.take_sharp(stopped + STILL_AFTER);
        stream.policy.sharp_sent();
        let cursor_tile = Rect::new(960, 640, 64, 64);
        let overlaps = |r: &Rect| r.x < cursor_tile.right() && cursor_tile.x < r.right() && r.y < cursor_tile.bottom() && cursor_tile.y < r.bottom();
        assert!(!rest.iter().any(overlaps), "the blink's tile is not yet due: {rest:?}");
        assert_eq!(rest.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum::<u64>(), 2560 * 1600 - 64 * 64);
        // The blink's own tile follows in the sharp step: an ordinary frame, when it is due.
        assert_eq!(stream.policy.sharp_at(stopped + STILL_AFTER), Some(stopped + Duration::from_millis(100) + STILL_AFTER));
        assert_eq!(stream.policy.take_sharp(stopped + Duration::from_millis(100) + STILL_AFTER), vec![cursor_tile]);
        // Blinks from then on are sharp.
        assert_eq!(stream.change(&[CURSOR], stopped + Duration::from_millis(630)), Quality::Sharp);
    }

    #[test]
    fn changes_around_the_threshold_do_not_flip_the_step() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        // A 320 x 352 video (440 blocks) at an uneven rate: 9 or 10 frames in 300 ms, so the
        // blocks changed within 300 ms go from 3960 to 4400, around the 4000 that mean motion.
        let video = [Rect::new(640, 320, 320, 352)];
        let mut now = start;
        for i in 0..150 {
            now += Duration::from_millis(if i % 2 == 0 { 25 } else { 40 });
            stream.change(&video, now);
        }
        assert_eq!(stream.step_changes, 1, "into motion once, and it stays: {:?}", stream.frames);
        assert_eq!(stream.policy.step(), Some(Quality::Motion));
        // The same video at a lower rate stays below the threshold: sharp throughout.
        let mut stream = Stream::new(2560, 1600, start);
        let mut now = start;
        for _ in 0..150 {
            now += Duration::from_millis(40);
            stream.change(&video, now);
        }
        assert_eq!(stream.step_changes, 0, "{:?}", stream.frames);
    }

    #[test]
    fn in_the_motion_step_the_sharp_pass_waits_for_calm_but_not_longer_than_the_hold() {
        let start = Instant::now();
        let mut stream = Stream::new(2560, 1600, start);
        // A 800 x 600 window dragged to the right for 3 s: what it leaves behind is still.
        let mut now = start;
        let mut passes_while_dragging = 0;
        for i in 0..90u32 {
            now += FRAME;
            stream.change(&[Rect::new(i * 16, 400, 816, 600)], now);
            if i == 89 {
                passes_while_dragging = stream.passes.len();
            }
        }
        assert!(stream.frames[3..].iter().all(|q| *q == Quality::Motion));
        // Areas became due from about 300 ms in; at most one pass per hold, not one per frame.
        assert!((1..=3).contains(&passes_while_dragging), "{:?}", stream.passes);
        for pair in stream.passes.windows(2) {
            assert!(pair[1] - pair[0] >= MAX_HOLD, "{:?}", stream.passes);
        }
        assert!(stream.step_changes <= 1 + 2 * passes_while_dragging, "{} changes of step", stream.step_changes);
    }
}
