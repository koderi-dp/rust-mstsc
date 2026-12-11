//! `--dump-frames DIR --dump-at SECONDS,...`: a diagnostic that writes the picture the window
//! shows to PNG files, so the display paths can be compared without a person looking.
//!
//! # What is written
//!
//! The texture [`rmstsc_render::Renderer::draw`] samples, at the session's resolution, before any
//! scaling, dimming or overlay: the renderer's desktop texture by default (filled from the
//! framebuffer), the compositor's output with `--gpu-compose` (with or without `--gpu-decode`).
//! Each file is an 8-bit RGB PNG with no colour chunks (no sRGB, gamma or ICC profile): its bytes
//! are the texels' red, green and blue bytes exactly as stored, whether the texture is BGRA or
//! RGBA and whether the window views it as sRGB (the view changes how the shader reads the bytes,
//! not the bytes). The fourth channel is left out: the renderer ignores it, and it differs between
//! the paths (0 in the framebuffer's `0x00RRGGBB`, what the server sent in the compositor).
//!
//! # Ordering on the GPU
//!
//! The read-back is a copy submitted on the window's queue and waited for. The compositor submits
//! each frame as one submission on the same queue before publishing it, so the copy sees every
//! frame published before it and none in part. With pictures on the GPU, a pending fence wait for
//! a decoded picture applies to the queue's next submission, which may be the copy: the copy then
//! waits for the decoder too, which delays it and changes nothing else.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// The latest time accepted, about 11.5 days: far beyond any test, small enough for `Duration`.
const MAX_SECONDS: f64 = 1_000_000.0;
/// How long a read-back may take on the GPU before it counts as failed.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// One `--dump-at` value: seconds after the connection is up, a finite number from 0.
pub fn parse_seconds(text: &str) -> Result<f64, String> {
    let seconds: f64 = text.trim().parse().map_err(|_| format!("{text:?} is not a number of seconds"))?;
    if !seconds.is_finite() || !(0.0..=MAX_SECONDS).contains(&seconds) {
        return Err(format!("{text:?} is not between 0 and {MAX_SECONDS} seconds"));
    }
    Ok(seconds)
}

/// `frame-<seconds>.png`, the seconds as Rust prints them (5 as `5`, 7.5 as `7.5`).
pub fn file_name(seconds: f64) -> String {
    format!("frame-{seconds}.png")
}

/// Times in seconds counted from the first time the session is up (a reconnect does not move
/// them), each taken once: when `--dump-frames` dumps, when `--debug-lose-device-at` destroys the
/// graphics device.
pub struct Schedule {
    /// Sorted, each time once.
    times: Vec<f64>,
    /// The first time not yet taken.
    next: usize,
    connected_at: Option<Instant>,
}

impl Schedule {
    pub fn new(times: &[f64]) -> Self {
        let mut times = times.to_vec();
        times.sort_by(f64::total_cmp);
        times.dedup();
        Self { times, next: 0, connected_at: None }
    }

    /// The session is up; only the first call counts.
    pub fn connected(&mut self, now: Instant) {
        self.connected_at.get_or_insert(now);
    }

    fn due_at(&self, seconds: f64) -> Option<Instant> {
        self.connected_at.map(|at| at + Duration::from_secs_f64(seconds))
    }

    /// When the next time falls due; `None` before the session is up and after the last.
    pub fn next_due(&self) -> Option<Instant> {
        self.due_at(*self.times.get(self.next)?)
    }

    /// The times due at `now`, in order; each is returned once.
    pub fn take_due(&mut self, now: Instant) -> Vec<f64> {
        let mut due = Vec::new();
        while let Some(&seconds) = self.times.get(self.next)
            && self.due_at(seconds).is_some_and(|at| at <= now)
        {
            due.push(seconds);
            self.next += 1;
        }
        due
    }

    /// Every time has been taken.
    pub fn finished(&self) -> bool {
        self.next >= self.times.len()
    }
}

/// When to dump, counted from the first time the session is up (a reconnect does not move it).
pub struct DumpPlan {
    pub dir: PathBuf,
    schedule: Schedule,
    /// A dump failed (logged at error level); the client exits with a failure code.
    pub failed: bool,
}

impl DumpPlan {
    pub fn new(dir: PathBuf, times: &[f64]) -> Self {
        Self { dir, schedule: Schedule::new(times), failed: false }
    }

    /// The session is up; only the first call counts.
    pub fn connected(&mut self, now: Instant) {
        self.schedule.connected(now);
    }

    /// When the next dump falls due; `None` before the session is up and after the last dump.
    pub fn next_due(&self) -> Option<Instant> {
        self.schedule.next_due()
    }

    /// The times due at `now`, in order; each is returned once.
    pub fn take_due(&mut self, now: Instant) -> Vec<f64> {
        self.schedule.take_due(now)
    }

    /// Every time has been taken.
    pub fn finished(&self) -> bool {
        self.schedule.finished()
    }

    /// The path of the file for `seconds`.
    pub fn path(&self, seconds: f64) -> PathBuf {
        self.dir.join(file_name(seconds))
    }
}

/// A picture as 8-bit RGB, rows top to bottom, no padding.
pub struct RgbImage {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Reads `texture` back from the GPU as RGB: the texels' red, green and blue bytes as stored,
/// in that order whatever the texture's byte order. Takes `Rgba8Unorm`, `Bgra8Unorm` and their
/// sRGB variants, with `COPY_SRC`; blocks until the GPU has done the copy (at most 10 s).
pub fn read_rgb(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> anyhow::Result<RgbImage> {
    use wgpu::TextureFormat as F;
    // Where red, green and blue are within a texel.
    let channels = match texture.format() {
        F::Rgba8Unorm | F::Rgba8UnormSrgb => [0, 1, 2],
        F::Bgra8Unorm | F::Bgra8UnormSrgb => [2, 1, 0],
        other => anyhow::bail!("cannot read back a {other:?} texture"),
    };
    anyhow::ensure!(texture.usage().contains(wgpu::TextureUsages::COPY_SRC), "the shown texture cannot be copied from");
    anyhow::ensure!(texture.dimension() == wgpu::TextureDimension::D2 && texture.sample_count() == 1, "not a plain 2D texture");
    let (width, height) = (texture.width(), texture.height());
    let row = width as usize * 4;
    // Rows of a texture-to-buffer copy start at multiples of 256 bytes.
    let padded_row = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
    let size = padded_row as u64 * u64::from(height);

    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rmstsc frame dump"),
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("rmstsc frame dump") });
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded_row as u32), rows_per_image: Some(height) },
        },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
    let submission = queue.submit([encoder.finish()]);
    // On native backends the future is ready at once.
    if let Some(error) = pollster::block_on(validation.pop()) {
        anyhow::bail!("the GPU refused the read-back: {error}");
    }
    let slice = buffer.slice(..);
    let (sender, receiver) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = sender.send(result);
    });
    device
        .poll(wgpu::PollType::Wait { submission_index: Some(submission), timeout: Some(READ_TIMEOUT) })
        .context("waiting for the read-back")?;
    receiver
        .recv_timeout(READ_TIMEOUT)
        .context("the read-back was not mapped")?
        .context("cannot map the read-back")?;
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    {
        let mapped = slice.get_mapped_range().context("cannot see the read-back")?;
        for texels in mapped.chunks(padded_row).take(height as usize) {
            for texel in texels[..row].as_chunks::<4>().0 {
                rgb.extend(channels.map(|c| texel[c]));
            }
        }
    }
    buffer.unmap();
    Ok(RgbImage { width, height, rgb })
}

/// Encodes `image` as an 8-bit RGB PNG with no colour chunks.
pub fn encode_png(image: &RgbImage, out: impl Write) -> anyhow::Result<()> {
    let mut encoder = png::Encoder::new(out, image.width, image.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image.rgb)?;
    writer.finish()?;
    Ok(())
}

/// Writes `image` to `path` as PNG, creating the directory if needed.
pub fn write_png(path: &Path, image: &RgbImage) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let file = std::fs::File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    encode_png(image, &mut out).with_context(|| format!("cannot write {}", path.display()))?;
    out.flush().with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
#[path = "dump_tests.rs"]
mod tests;
