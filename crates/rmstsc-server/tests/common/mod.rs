//! What the end-to-end tests of the picture share: a sink that composes into memory and reads the
//! counter of [`ClockScreen`], and that screen, whose pictures carry their number so the sink can
//! tell each shown frame's age. Windows only, as the tests that use it.
#![allow(dead_code, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmstsc_server::{CaptureError, DisplayState, FrameInfo, OutputInfo, Rect, ScreenAccess, ScreenSource, SourceEvent, pattern};
use rmstsc_session::GraphicsSink;
use rmstsc_session::graphics::{Avc444Variant, Avc444View, Color, Picture, Point, Rect as SinkRect, Region};

pub const WIDTH: u16 = 800;
pub const HEIGHT: u16 = 600;

// ---- A sink that composes into memory ------------------------------------------------------------

/// What the sink composed: each surface's pixels (`0x00RRGGBB`), the mapped one, and counts.
#[derive(Default)]
pub struct Canvas {
    pub surfaces: HashMap<u16, (u16, u16, Vec<u32>)>,
    pub shown: Option<u16>,
    pub frames: u64,
    pub pictures: u64,
    /// Pictures for a surface the sink does not have, or larger than it.
    pub stray: u64,
    /// With [`ClockScreen`]: each frame that drew the counter, when it ended and the counter's
    /// value then (`None`: unreadable).
    pub stamps: Option<Vec<(Instant, Option<u64>)>>,
    /// The frame being drawn drew over the counter.
    pub counter_drawn: bool,
    /// Only the counter's strip is painted (composing the whole picture of every frame is slow in
    /// a debug build).
    pub counter_only: bool,
}

impl Canvas {
    /// The mapped surface's size and pixels.
    pub fn picture(&self) -> Option<(u16, u16, Vec<u32>)> {
        self.surfaces.get(&self.shown?).cloned()
    }
}

pub type SharedCanvas = Arc<Mutex<Canvas>>;

pub struct CanvasSink(pub SharedCanvas);

/// MS-RDPEGFX's conversion of AVC420 pictures: BT.709, full range.
pub fn rgb(y: u8, u: u8, v: u8) -> u32 {
    let (y, u, v) = (f32::from(y), f32::from(u) - 128.0, f32::from(v) - 128.0);
    let clamp = |c: f32| c.round().clamp(0.0, 255.0) as u32;
    let r = clamp(y + 1.5748 * v);
    let g = clamp(y - 0.1873 * u - 0.4681 * v);
    let b = clamp(y + 1.8556 * u);
    (r << 16) | (g << 8) | b
}

impl CanvasSink {
    /// `rect` of `picture` (from `from` of the picture) onto `surface`.
    fn paint(&self, surface: u16, picture: &Picture<'_>, rect: SinkRect, from: (u16, u16)) {
        let mut canvas = self.0.lock().unwrap();
        canvas.pictures += 1;
        let Picture::Planes(planes) = picture else {
            canvas.stray += 1;
            return;
        };
        let Some(&(w, h, _)) = canvas.surfaces.get(&surface) else {
            canvas.stray += 1;
            return;
        };
        if rect.right > w || rect.bottom > h {
            canvas.stray += 1;
        }
        let Some((_, _, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        for y in rect.top..rect.bottom.min(h) {
            let py = usize::from(y - rect.top + from.1);
            let (Some(luma), Some(u), Some(v)) = (planes.luma_row(py), planes.u_row(py / 2), planes.v_row(py / 2)) else { continue };
            for x in rect.left..rect.right.min(w) {
                let px = usize::from(x - rect.left + from.0);
                if let (Some(&l), Some(&u), Some(&v)) = (luma.get(px), u.get(px / 2), v.get(px / 2)) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = rgb(l, u, v);
                }
            }
        }
    }
}

impl GraphicsSink for CanvasSink {
    fn reset(&mut self, _: u16, _: u16) {
        let mut canvas = self.0.lock().unwrap();
        canvas.surfaces.clear();
        canvas.shown = None;
    }
    fn restart(&mut self) {
        self.reset(0, 0);
    }
    fn create_surface(&mut self, surface: u16, width: u16, height: u16) {
        let pixels = vec![0; usize::from(width) * usize::from(height)];
        self.0.lock().unwrap().surfaces.insert(surface, (width, height, pixels));
    }
    fn delete_surface(&mut self, surface: u16) {
        self.0.lock().unwrap().surfaces.remove(&surface);
    }
    fn map_surface(&mut self, surface: u16, _: u32, _: u32) {
        self.0.lock().unwrap().shown = Some(surface);
    }
    fn map_surface_scaled(&mut self, surface: u16, _: u32, _: u32, _: u32, _: u32) {
        self.0.lock().unwrap().shown = Some(surface);
    }
    fn upload_rgba(&mut self, surface: u16, dest: SinkRect, rgba: &[u8]) {
        let mut canvas = self.0.lock().unwrap();
        let Some((w, h, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        let (w, h) = (*w, *h);
        let row = usize::from(dest.right - dest.left);
        for y in dest.top..dest.bottom.min(h) {
            for x in dest.left..dest.right.min(w) {
                let i = (usize::from(y - dest.top) * row + usize::from(x - dest.left)) * 4;
                if let Some(p) = rgba.get(i..i + 3) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2]);
                }
            }
        }
    }
    fn invalidate(&mut self, _: u16, _: SinkRect) {}
    fn write_alpha(&mut self, _: u16, _: SinkRect, _: &[u8]) {}
    fn solid_fill(&mut self, surface: u16, color: Color, rects: &[SinkRect]) {
        let mut canvas = self.0.lock().unwrap();
        let Some((w, h, pixels)) = canvas.surfaces.get_mut(&surface) else { return };
        let (w, h) = (*w, *h);
        let c = (u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b);
        for r in rects {
            for y in r.top..r.bottom.min(h) {
                for x in r.left..r.right.min(w) {
                    pixels[usize::from(y) * usize::from(w) + usize::from(x)] = c;
                }
            }
        }
    }
    fn surface_to_surface(&mut self, _: u16, _: SinkRect, _: u16, _: &[Point]) {}
    fn surface_to_cache(&mut self, _: u16, _: SinkRect, _: u16) {}
    fn cache_to_surface(&mut self, _: u16, _: u16, _: &[Point]) {}
    fn evict(&mut self, _: u16) {}
    fn avc420(&mut self, surface: u16, picture: Picture<'_>, regions: &[Region]) {
        if regions.iter().any(|r| r.rect.bottom > STRIP.1 && r.rect.left < STRIP.0) {
            self.0.lock().unwrap().counter_drawn = true;
        }
        let counter_only = self.0.lock().unwrap().counter_only;
        for region in regions {
            let mut rect = region.rect;
            if counter_only {
                rect.top = rect.top.max(STRIP.1);
                rect.right = rect.right.min(STRIP.0);
                if rect.top >= rect.bottom || rect.left >= rect.right {
                    continue;
                }
            }
            self.paint(surface, &picture, rect, (rect.left, rect.top));
        }
    }
    fn avc420_at(&mut self, surface: u16, picture: Picture<'_>, dest: SinkRect) {
        self.paint(surface, &picture, dest, (0, 0));
    }
    fn avc444(&mut self, _: u16, _: Avc444Variant, _: Option<Avc444View<'_>>, _: Option<Avc444View<'_>>) {
        self.0.lock().unwrap().stray += 1;
    }
    fn start_frame(&mut self) {}
    fn end_frame(&mut self) {
        let mut canvas = self.0.lock().unwrap();
        canvas.frames += 1;
        if std::mem::take(&mut canvas.counter_drawn) && canvas.stamps.is_some() {
            let value = canvas.picture().and_then(|(w, _, pixels)| read_counter(w, &pixels));
            canvas.stamps.as_mut().unwrap().push((Instant::now(), value));
        }
    }
}

/// The largest difference of one colour channel.
pub fn distance(a: u32, b: u32) -> u32 {
    let channel = |v: u32, shift: u32| (v >> shift) & 0xFF;
    [0, 8, 16].iter().map(|s| channel(a, *s).abs_diff(channel(b, *s))).max().unwrap_or(0)
}

pub fn output() -> OutputInfo {
    OutputInfo { name: "FAKE".to_owned(), width: u32::from(WIDTH), height: u32::from(HEIGHT), left: 0, top: 0, desktop: (0, 0, u32::from(WIDTH), u32::from(HEIGHT)) }
}

/// Where the counter's strip starts: its blocks lie left of `.0`, below `.1`.
pub const STRIP: (u16, u16) = (COUNTER_BITS * COUNTER_BLOCK, HEIGHT - COUNTER_BLOCK);
pub const COUNTER_BITS: u16 = 16;
pub const COUNTER_BLOCK: u16 = 32;

/// The counter's value in a picture `width` wide, when every block is plainly black or white.
pub fn read_counter(width: u16, pixels: &[u32]) -> Option<u64> {
    let mut value = 0;
    for bit in 0..COUNTER_BITS {
        let (x, y) = (bit * COUNTER_BLOCK + COUNTER_BLOCK / 2, STRIP.1 + COUNTER_BLOCK / 2);
        let pixel = *pixels.get(usize::from(y) * usize::from(width) + usize::from(x))?;
        if distance(pixel, 0xFF_FFFF) <= 48 {
            value |= 1 << bit;
        } else if distance(pixel, 0) > 48 {
            return None;
        }
    }
    Some(value)
}

/// The moving pattern with a counter along the bottom: the number of the picture in sixteen black
/// or white blocks. The picture moves on with the clock, as the pattern's does; when each one was
/// captured is noted, so the client's sink can tell a shown frame's age. With `noise`, an area of
/// that size in the middle is new noise in every picture, which no encoder makes small.
#[derive(Clone, Default)]
pub struct ClockScreen {
    pub captured: Arc<Mutex<HashMap<u64, Instant>>>,
    pub noise: Option<(u16, u16)>,
    /// A grain (see [`grain_amplitude`]) over the whole picture, new in every picture: the whole screen moves,
    /// and how large a frame is depends on the quantiser.
    pub grain: bool,
    /// The grain at its loudest everywhere: a frame at sharp quality is several times a motion one.
    pub loud: bool,
    /// Nothing changes while set.
    pub still: Arc<AtomicBool>,
    /// Console text over the whole picture, scrolled up by one line of text in every picture.
    pub text: bool,
    /// The time between pictures; [`pattern::FRAME_INTERVAL`] when not given.
    pub interval: Option<Duration>,
}

/// Where the noise lies, for a size.
pub fn noise_rect((width, height): (u16, u16)) -> Rect {
    Rect::new(u32::from((WIDTH - width) / 2), u32::from((HEIGHT - height) / 2), u32::from(width), u32::from(height))
}

impl ClockScreen {
    pub fn captured(&self, number: u64) -> Option<Instant> {
        self.captured.lock().unwrap().get(&number).copied()
    }
}

impl ScreenAccess for ClockScreen {
    fn primary_output(&self) -> Result<OutputInfo, CaptureError> {
        Ok(output())
    }
    fn open(&self) -> Result<Box<dyn ScreenSource>, CaptureError> {
        Ok(Box::new(ClockSource {
            captured: self.captured.clone(),
            noise: self.noise.map(noise_rect),
            grain: self.grain,
            loud: self.loud,
            still: self.still.clone(),
            text: self.text,
            interval: self.interval.unwrap_or(pattern::FRAME_INTERVAL),
            started: Instant::now(),
            number: 0,
        }))
    }
    fn display_state(&self) -> Option<DisplayState> {
        Some(DisplayState::On)
    }
    fn wake_display(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn keep_display_on(&self) -> std::io::Result<Box<dyn std::any::Any>> {
        Ok(Box::new(()))
    }
}

/// The grain's amplitude: each pixel goes up to this much lighter or darker, by bands of 16 rows
/// from 4 to 48 (so the frames shrink step by step as the quantiser rises, not all at once).
pub fn grain_amplitude(y: u32) -> i16 {
    4 + i16::try_from((y / 16) % 12).unwrap() * 4
}
/// The grain's table: four screens' worth of offsets. Picture `n` reads it from an offset of its
/// own, so one picture's grain is another's moved by a random distance, too far for an encoder to
/// find (a hash per pixel is too slow in a debug build).
pub const GRAIN_TABLE: usize = 4 * WIDTH as usize * HEIGHT as usize;

pub fn grain_table() -> &'static [i16] {
    static TABLE: std::sync::OnceLock<Vec<i16>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut h: u64 = 0x2545_F491_4F6C_DD1D;
        (0..GRAIN_TABLE)
            .map(|_| {
                h ^= h << 13;
                h ^= h >> 7;
                h ^= h << 17;
                i16::try_from(h >> 56).unwrap() - 128
            })
            .collect()
    })
}

/// The height of a line of text, and of the page the text scrolls through (it wraps round).
const TEXT_LINE: usize = 16;
const TEXT_PAGE_ROWS: usize = 75 * TEXT_LINE;

/// A page of console text, as BGRA rows [`WIDTH`] wide: light grey characters of 8 x 16 on
/// near-black, lines of different lengths. The glyphs are made-up patterns, the same for the same
/// character, so the encoder sees text-like repetition.
fn text_page() -> &'static [u8] {
    static PAGE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PAGE.get_or_init(|| {
        let mix = |mut h: u64| {
            h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            h ^ (h >> 31)
        };
        let columns = usize::from(WIDTH) / 8;
        let mut page = Vec::with_capacity(TEXT_PAGE_ROWS * usize::from(WIDTH) * 4);
        for y in 0..TEXT_PAGE_ROWS {
            let (line, row) = (y / TEXT_LINE, y % TEXT_LINE);
            let length = (mix(line as u64 + 1) % columns as u64) as usize;
            for x in 0..usize::from(WIDTH) {
                let (column, dx) = (x / 8, x % 8);
                let ch = mix((line as u64) << 16 | column as u64) % 96;
                let lit = column < length && ch >= 16 && (3..13).contains(&row) && (1..7).contains(&dx) && mix(ch << 8 | (row as u64) << 4 | dx as u64) % 5 < 2;
                page.extend_from_slice(if lit { &[0xC0, 0xC0, 0xC0, 0xFF] } else { &[0x0C, 0x0C, 0x0C, 0xFF] });
            }
        }
        page
    })
}

pub struct ClockSource {
    captured: Arc<Mutex<HashMap<u64, Instant>>>,
    noise: Option<Rect>,
    grain: bool,
    loud: bool,
    still: Arc<AtomicBool>,
    text: bool,
    interval: Duration,
    started: Instant,
    /// The picture the capture has; 0 before the first.
    number: u64,
}

impl ClockSource {
    fn bar(&self, number: u64) -> Rect {
        Rect::new(u32::from(pattern::bar_x(number, WIDTH)), 0, u32::from(pattern::BAR_WIDTH), u32::from(HEIGHT))
    }

    /// A cheap hash of the place and the picture's number.
    fn hash(&self, x: u16, y: u16) -> u32 {
        let mut h = (u64::from(x) << 32 | u64::from(y) << 16) ^ self.number.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = (h ^ (h >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        u32::try_from((h ^ (h >> 32)) & 0xFF_FFFF).unwrap()
    }

    /// `r` of the picture with the grain over it, as BGRA.
    fn grain_rect(&self, r: Rect) -> Vec<u8> {
        let table = grain_table();
        let key = usize::try_from(self.number.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40).unwrap() % GRAIN_TABLE;
        let mut out = Vec::with_capacity(usize::try_from(r.width * r.height * 4).unwrap());
        for y in r.y..r.bottom() {
            let amplitude = if self.loud { 128 } else { grain_amplitude(y) };
            for x in r.x..r.right() {
                let base = self.pixel(x as u16, y as u16);
                let g = if y >= u32::from(STRIP.1) && x < u32::from(STRIP.0) { 0 } else { table[(y as usize * usize::from(WIDTH) + x as usize + key) % GRAIN_TABLE] * amplitude / 128 };
                let channel = |shift: u32| ((base >> shift) & 0xFF) as i16;
                let add = |c: i16| (c + g).clamp(0, 255) as u8;
                out.extend_from_slice(&[add(channel(0)), add(channel(8)), add(channel(16)), 0xFF]);
            }
        }
        out
    }

    /// `r` of the scrolled text with the counter over it, as BGRA: rows copied from the page.
    fn text_rect(&self, r: Rect) -> Vec<u8> {
        let page = text_page();
        let first = usize::try_from(self.number).unwrap() * TEXT_LINE % TEXT_PAGE_ROWS;
        let mut out = Vec::with_capacity(usize::try_from(r.width * r.height * 4).unwrap());
        for y in r.y..r.bottom() {
            let row = (first + y as usize) % TEXT_PAGE_ROWS * usize::from(WIDTH) * 4;
            for x in r.x..r.right() {
                if y >= u32::from(STRIP.1) && x < u32::from(STRIP.0) {
                    let [_, red, green, blue] = self.pixel(x as u16, y as u16).to_be_bytes();
                    out.extend_from_slice(&[blue, green, red, 0xFF]);
                } else {
                    let at = row + x as usize * 4;
                    out.extend_from_slice(&page[at..at + 4]);
                }
            }
        }
        out
    }

    fn pixel(&self, x: u16, y: u16) -> u32 {
        if y >= STRIP.1 && x < STRIP.0 {
            if self.number >> (x / COUNTER_BLOCK) & 1 == 1 { 0xFF_FFFF } else { 0 }
        } else if self.noise.is_some_and(|n| (n.x..n.right()).contains(&u32::from(x)) && (n.y..n.bottom()).contains(&u32::from(y))) {
            self.hash(x, y)
        } else {
            pattern::screen_pixel(pattern::bar_x(self.number, WIDTH), x, y)
        }
    }
}

impl ScreenSource for ClockSource {
    fn output(&self) -> OutputInfo {
        output()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        let due = |n: u64| self.started + self.interval * u32::try_from(n).unwrap();
        if self.number > 0 && self.still.load(Ordering::SeqCst) {
            std::thread::sleep(timeout);
            return Ok(SourceEvent::NoChange);
        }
        if self.number > 0 {
            let next = due(self.number);
            let now = Instant::now();
            if now < next {
                std::thread::sleep((next - now).min(timeout));
                if Instant::now() < next {
                    return Ok(SourceEvent::NoChange);
                }
            }
        }
        let before = self.number;
        let number = 1 + u64::try_from(self.started.elapsed().as_micros() / self.interval.as_micros()).unwrap();
        self.number = number;
        self.captured.lock().unwrap().insert(number, Instant::now());
        // The whole picture first, and every time with the grain or the text.
        let dirty = if before == 0 || self.grain || self.text {
            vec![Rect::new(0, 0, u32::from(WIDTH), u32::from(HEIGHT))]
        } else {
            let mut dirty = vec![self.bar(before), self.bar(number), Rect::new(0, u32::from(STRIP.1), u32::from(STRIP.0), u32::from(COUNTER_BLOCK))];
            dirty.extend(self.noise);
            dirty
        };
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty, ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.number > 0
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        if self.grain {
            return Ok(rects.iter().map(|r| self.grain_rect(r.clip(u32::from(WIDTH), u32::from(HEIGHT)))).collect());
        }
        if self.text {
            return Ok(rects.iter().map(|r| self.text_rect(r.clip(u32::from(WIDTH), u32::from(HEIGHT)))).collect());
        }
        Ok(rects
            .iter()
            .map(|r| r.clip(u32::from(WIDTH), u32::from(HEIGHT)))
            .map(|r| {
                (r.y..r.bottom())
                    .flat_map(|y| (r.x..r.right()).map(move |x| (x, y)))
                    .flat_map(|(x, y)| {
                        let [_, r, g, b] = self.pixel(u16::try_from(x).unwrap(), u16::try_from(y).unwrap()).to_be_bytes();
                        [b, g, r, 0xFF]
                    })
                    .collect()
            })
            .collect())
    }
}
