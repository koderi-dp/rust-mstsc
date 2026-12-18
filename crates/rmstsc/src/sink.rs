//! The headless client's graphics sink: it takes every picture IronRDP's pipeline (or the frame
//! streams of the own transport) decoded, and counts the frames. The headless client shows
//! nothing; with the own transport it needs a sink to offer frames on streams of their own (plan
//! 7), which are drawn only into a sink.

use std::sync::atomic::{AtomicU64, Ordering};

use rmstsc_session::graphics::{Avc444Variant, Avc444View, Color, Picture, Point, Rect, Region};
use rmstsc_session::{GraphicsSink, GraphicsSinkFactory};

static FRAMES: AtomicU64 = AtomicU64::new(0);

/// Frames every counting sink of this process completed.
pub fn frames_composed() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// Makes a counting sink for each connection.
pub fn counting_sinks() -> GraphicsSinkFactory {
    GraphicsSinkFactory::new(|| Box::new(CountingSink))
}

/// Takes everything, keeps nothing, counts frames.
struct CountingSink;

impl GraphicsSink for CountingSink {
    fn reset(&mut self, _: u16, _: u16) {}
    fn restart(&mut self) {}
    fn create_surface(&mut self, _: u16, _: u16, _: u16) {}
    fn delete_surface(&mut self, _: u16) {}
    fn map_surface(&mut self, _: u16, _: u32, _: u32) {}
    fn map_surface_scaled(&mut self, _: u16, _: u32, _: u32, _: u32, _: u32) {}
    fn upload_rgba(&mut self, _: u16, _: Rect, _: &[u8]) {}
    fn invalidate(&mut self, _: u16, _: Rect) {}
    fn write_alpha(&mut self, _: u16, _: Rect, _: &[u8]) {}
    fn solid_fill(&mut self, _: u16, _: Color, _: &[Rect]) {}
    fn surface_to_surface(&mut self, _: u16, _: Rect, _: u16, _: &[Point]) {}
    fn surface_to_cache(&mut self, _: u16, _: Rect, _: u16) {}
    fn cache_to_surface(&mut self, _: u16, _: u16, _: &[Point]) {}
    fn evict(&mut self, _: u16) {}
    fn avc420(&mut self, _: u16, _: Picture<'_>, _: &[Region]) {}
    fn avc420_at(&mut self, _: u16, _: Picture<'_>, _: Rect) {}
    fn avc444(&mut self, _: u16, _: Avc444Variant, _: Option<Avc444View<'_>>, _: Option<Avc444View<'_>>) {}
    fn start_frame(&mut self) {}
    fn end_frame(&mut self) {
        FRAMES.fetch_add(1, Ordering::Relaxed);
    }
}
