//! H.264 for the graphics pipeline (plan 5 task 3).
//!
//! The pipeline code (`gfx`) reaches the encoder only through [`ScreenEncoder`], which names no
//! operating system: changed areas of the screen (or the capture's picture on the GPU) go in,
//! Annex B frames come out. Two implementations:
//!
//! - [`GpuScreenEncoder`] (task 4): the platform's GPU encoder (`rmstsc_platform::encode`; on
//!   Windows a Media Foundation transform, the GPU's own where there is one). With a capture that
//!   has its picture on the GPU, the picture goes to the encoder there and is never copied to
//!   memory; other sources (the test pattern) hand over changed areas in memory. The quantiser is
//!   chosen per frame ([`GPU_MOTION_QP`], [`GPU_SHARP_QP`], raised by `rate::RateControl` when the
//!   link backs up), so a change of quality step is an ordinary frame where the encoder sharpens
//!   an unchanged picture that way (measured when it starts), and a key frame where it does not.
//! - [`OpenH264Encoder`]: the screen as one I420 picture in memory, encoded on the CPU; the
//!   fallback where no GPU encoder can be set up, and with `--no-gpu-encode`.
//!
//! [`open_encoder`] picks one. A Linux server would add a VA-API or Vulkan Video encoder behind
//! the same platform interface.
//!
//! **Colour.** MS-RDPEGFX has the client turn AVC420 pictures into RGB with the BT.709 full-range
//! matrix (3.3.8.3.1), and our client does exactly that, so the picture is made with the same
//! matrix. (IronRDP's own OpenH264 encoder converts with BT.601 limited range, which would shift
//! every colour; it is not used.)
//!
//! **Size.** The surface is the desktop's size, which may be odd. The coded picture is the desktop
//! rounded up to whole 16-pixel macroblocks, the right and bottom padding repeating the last column
//! and row (cheaper to code than black, and nothing bleeds into the desktop's edge); the regions
//! sent with each frame lie inside the desktop, so the client never shows the padding. 2560 x 1600
//! needs none; 2880 x 1800 is coded as 2880 x 1808. OpenH264 encodes up to 3840 x 2160.
//!
//! **Quality steps.** Each [`Quality`] has its own OpenH264 encoder, because OpenH264's safe API
//! fixes the quantiser range when the encoder starts. Switching from one to the other starts with
//! a key frame, since the other encoder's references are not what the client last decoded. The
//! regions of that key frame still say which areas the client copies to the surface: a motion key
//! frame does not blur still areas that were sent sharp. Measured (2026-12-12): only the upper
//! quantiser bound has an effect on a key frame (OpenH264's rate control starts near 24-26 and a
//! lower bound below that changes nothing), a maximum of 16 is refused when the encoder starts at
//! 640 x 400, and sending an unchanged picture again gives skipped blocks only (no refinement), so
//! the sharp step must be a key frame of its own. Task 4's encoder changes quality per frame
//! without a key frame.
//!
//! Within a step, frames are ordinary (P) frames at that step's bounds: a 2 x 20 cursor in the
//! sharp step at 2560 x 1600 is about 1.7 KB and 31 ms (`small_change_cost`). And once the sharp
//! encoder has made its key frame, everything the client's decoder holds is at sharp quality, so
//! a later sharp pass in the sharp step only tells the client to copy more of it: an ordinary
//! frame too. `refine::Policy` keeps the changes of step to real motion.
//!
//! The picture is updated only where the screen changed: the conversion runs on changed pixels
//! only, once, on the capture thread (never on the server's async runtime).

use std::time::{Duration, Instant};

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, QpRange, RateControlMode, UsageType,
    VuiConfig,
};
use openh264::formats::YUVSlices;
use rmstsc_platform::capture::{GpuDevice, GpuFrame, Rect};
use rmstsc_platform::encode::{EncoderChoice, GpuEncoder};
use tracing::{info, warn};

use crate::refine::Quality;

/// Side of an H.264 macroblock.
pub const MACROBLOCK: u32 = 16;
/// OpenH264's largest picture: 3840 pixels on the long side, 2160 on the short (level 5.2).
pub const MAX_LONG_SIDE: u32 = 3840;
pub const MAX_SHORT_SIDE: u32 = 2160;

/// Quantiser bounds (0 best, 51 worst) while things move: text is readable, frames stay small.
pub const MOTION_QP: (u8, u8) = (22, 34);
/// Bit rate given to OpenH264 while things move. With frame skipping off (a skipped frame would
/// lose its regions) OpenH264 does not hold a bit rate (it says so on stdout when it starts); the
/// quantiser bounds are what limit frame sizes. Task 4 does real rate control from the client's
/// acknowledgements.
pub const MOTION_BITRATE: u32 = 20_000_000;
/// Quantiser bounds for the sharp pass: text as close to the screen as 4:2:0 colour allows. 18 is
/// the lowest maximum OpenH264 accepted in every case measured.
pub const SHARP_QP: (u8, u8) = (12, 18);
/// The sharp pass is a few frames after motion stops; its rate target only keeps OpenH264's rate
/// control from pushing the quantiser to the top of its range.
pub const SHARP_BITRATE: u32 = 200_000_000;

/// The GPU encoder's quantiser while things move, before rate control raises it. Measured
/// 2026-12-12 on the Qualcomm encoder (2560 x 1600, scrolling text): about 20 KB and 8 ms a frame.
pub const GPU_MOTION_QP: u8 = 30;
/// The GPU encoder's quantiser for still pictures and the sharp pass.
pub const GPU_SHARP_QP: u8 = 16;
/// The motion quantiser is never raised past this.
pub const GPU_MAX_QP: u8 = 42;

/// Which encoder the server uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncoderPreference {
    /// For a capture with its picture on the GPU: the GPU's encoder, else the OS's software
    /// encoder, else OpenH264. For sources whose pictures are in memory (the test pattern):
    /// OpenH264, whose colour conversion is exact (the GPU's video processor is up to about one
    /// level off in colour, measured on the Qualcomm GPU 2026-12-12), and which needs no copy
    /// to the GPU.
    #[default]
    Auto,
    /// Only the GPU's encoder, for any source; OpenH264 when there is none.
    HardwareOnly,
    /// OpenH264 on the CPU (`--no-gpu-encode`).
    Cpu,
}

/// The coded picture's size for a desktop of `width` x `height`: whole macroblocks.
pub fn coded_size(width: u32, height: u32) -> (u32, u32) {
    (width.next_multiple_of(MACROBLOCK), height.next_multiple_of(MACROBLOCK))
}

/// Whether OpenH264 can encode a desktop of this size.
pub fn encodable(width: u32, height: u32) -> bool {
    let (w, h) = coded_size(width, height);
    w > 0 && h > 0 && w.max(h) <= MAX_LONG_SIDE && w.min(h) <= MAX_SHORT_SIDE
}

/// `rect` clipped to the desktop and widened to even coordinates (whole 2 x 2 colour blocks),
/// except at an odd right or bottom edge of the desktop.
pub fn even(rect: Rect, width: u32, height: u32) -> Rect {
    let rect = rect.clip(width, height);
    if rect.is_empty() {
        return rect;
    }
    let (x, y) = (rect.x & !1, rect.y & !1);
    let right = rect.right().next_multiple_of(2).min(width);
    let bottom = rect.bottom().next_multiple_of(2).min(height);
    Rect::new(x, y, right - x, bottom - y)
}

/// The desktop as an I420 picture (BT.709, full range) of the coded size.
pub struct Picture {
    width: u32,
    height: u32,
    coded_width: u32,
    coded_height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

// BT.709 full range in 16-bit fixed point: Y = 0.2126 R + 0.7152 G + 0.0722 B,
// Cb = (B - Y) / 1.8556 + 128, Cr = (R - Y) / 1.5748 + 128. Each row of weights sums to 65536 or 0.
const Y_WEIGHTS: [i64; 3] = [13_933, 46_871, 4_732];
const CB_WEIGHTS: [i64; 3] = [-7_509, -25_259, 32_768];
const CR_WEIGHTS: [i64; 3] = [32_768, -29_763, -3_005];

impl Picture {
    /// A black picture for a desktop of `width` x `height` (both at least 1).
    pub fn new(width: u32, height: u32) -> Self {
        let (coded_width, coded_height) = coded_size(width.max(1), height.max(1));
        let luma = usize::try_from(coded_width * coded_height).unwrap_or(0);
        Self {
            width: width.max(1),
            height: height.max(1),
            coded_width,
            coded_height,
            y: vec![0; luma],
            u: vec![128; luma / 4],
            v: vec![128; luma / 4],
        }
    }

    /// The desktop's size.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The coded picture's size.
    pub fn coded_size(&self) -> (u32, u32) {
        (self.coded_width, self.coded_height)
    }

    /// Puts `rect` of the desktop into the picture from `bgra` (tight rows of `rect.width` BGRA
    /// pixels). `rect` must be what [`even`] gives; returns `false`, changing nothing, otherwise.
    pub fn write_bgra(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        let fits = rect.x.is_multiple_of(2)
            && rect.y.is_multiple_of(2)
            && rect.right() <= self.width
            && rect.bottom() <= self.height
            && (rect.right().is_multiple_of(2) || rect.right() == self.width)
            && (rect.bottom().is_multiple_of(2) || rect.bottom() == self.height)
            && usize::try_from(u64::from(rect.width) * u64::from(rect.height) * 4).is_ok_and(|len| bgra.len() == len);
        if !fits || rect.is_empty() {
            return fits;
        }
        let (stride, chroma_stride) = (self.coded_width as usize, self.coded_width as usize / 2);
        let (rx, ry, rw, rh) = (rect.x as usize, rect.y as usize, rect.width as usize, rect.height as usize);
        let rgb = |col: usize, row: usize| {
            let at = (row * rw + col) * 4;
            [i64::from(bgra[at + 2]), i64::from(bgra[at + 1]), i64::from(bgra[at])]
        };
        for row in 0..rh {
            let line = &mut self.y[(ry + row) * stride + rx..][..rw];
            for (col, out) in line.iter_mut().enumerate() {
                let [r, g, b] = rgb(col, row);
                let luma = (Y_WEIGHTS[0] * r + Y_WEIGHTS[1] * g + Y_WEIGHTS[2] * b + 32_768) >> 16;
                *out = luma.clamp(0, 255) as u8;
            }
        }
        // Each colour sample averages the pixels of its 2 x 2 block that lie in `rect` (all four,
        // except along an odd edge of the desktop).
        for block_row in 0..rh.div_ceil(2) {
            for block_col in 0..rw.div_ceil(2) {
                let (mut sum, mut count) = ([0i64; 3], 0i64);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (col, row) = (block_col * 2 + dx, block_row * 2 + dy);
                    if col < rw && row < rh {
                        let p = rgb(col, row);
                        sum = [sum[0] + p[0], sum[1] + p[1], sum[2] + p[2]];
                        count += 1;
                    }
                }
                let chroma = |w: [i64; 3]| {
                    let scaled = w[0] * sum[0] + w[1] * sum[1] + w[2] * sum[2];
                    ((scaled + count * ((128 << 16) + 32_768)).div_euclid(count << 16)).clamp(0, 255) as u8
                };
                let at = (ry / 2 + block_row) * chroma_stride + rx / 2 + block_col;
                self.u[at] = chroma(CB_WEIGHTS);
                self.v[at] = chroma(CR_WEIGHTS);
            }
        }
        self.pad(rect);
        true
    }

    /// Repeats the last column and row of the desktop into the padding, where `rect` touches them.
    fn pad(&mut self, rect: Rect) {
        let (stride, chroma_stride) = (self.coded_width as usize, self.coded_width as usize / 2);
        let (width, height) = (self.width as usize, self.height as usize);
        let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
        if rect.right() == self.width {
            for row in rect.y as usize..rect.bottom() as usize {
                let line = &mut self.y[row * stride..][..stride];
                let last = line[width - 1];
                line[width..].fill(last);
            }
            for row in rect.y as usize / 2..(rect.bottom() as usize).div_ceil(2) {
                for plane in [&mut self.u, &mut self.v] {
                    let line = &mut plane[row * chroma_stride..][..chroma_stride];
                    let last = line[chroma_width - 1];
                    line[chroma_width..].fill(last);
                }
            }
        }
        if rect.bottom() == self.height {
            let (top, bottom) = self.y.split_at_mut(height * stride);
            let last = &top[(height - 1) * stride..];
            for row in bottom.chunks_exact_mut(stride) {
                row.copy_from_slice(last);
            }
            for plane in [&mut self.u, &mut self.v] {
                let (top, bottom) = plane.split_at_mut(chroma_height * chroma_stride);
                let last = &top[(chroma_height - 1) * chroma_stride..];
                for row in bottom.chunks_exact_mut(chroma_stride) {
                    row.copy_from_slice(last);
                }
            }
        }
    }

    fn yuv(&self) -> YUVSlices<'_> {
        let (w, h) = (self.coded_width as usize, self.coded_height as usize);
        YUVSlices::new((&self.y, &self.u, &self.v), (w, h), (w, w / 2, w / 2))
    }

    #[cfg(test)]
    fn planes(&self) -> (&[u8], &[u8], &[u8]) {
        (&self.y, &self.u, &self.v)
    }
}

/// One encoded frame.
#[derive(Debug)]
pub struct Encoded {
    /// Annex B, as `RFX_AVC420_BITMAP_STREAM` carries it.
    pub data: Vec<u8>,
    /// An IDR or I frame: the client needs nothing before it.
    pub key: bool,
    /// How long OpenH264 took.
    pub took: Duration,
}

/// Errors from OpenH264, as text (its error type is not `Send` across our threads' needs).
#[derive(Debug)]
pub struct EncodeError(pub String);

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "H.264 encoding failed: {}", self.0)
    }
}

impl std::error::Error for EncodeError {}

/// What an encoder is, for the log and the statistics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderDescription {
    /// Such as "OpenH264" or the GPU encoder's name and adapter.
    pub name: String,
    /// The GPU encodes.
    pub hardware: bool,
    /// The picture comes from the capture on the GPU, not from memory.
    pub gpu_input: bool,
}

/// An H.264 encoder for one desktop, as the pipeline uses it. Implementations keep the screen's
/// picture themselves (or take the capture's on the GPU); the pipeline tells them what changed
/// and asks for frames. Used on the capture thread only.
pub trait ScreenEncoder {
    /// The desktop's size.
    fn size(&self) -> (u32, u32);
    /// What the encoder is.
    fn describe(&self) -> EncoderDescription;
    /// Takes the changed area `rect` (as [`even`] gives it) from `bgra`, tight rows of
    /// `rect.width` BGRA pixels. `false`, changing nothing, when they do not fit or the encoder
    /// takes its picture from the GPU instead ([`ScreenEncoder::wants_gpu_picture`]).
    fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool;
    /// Whether frames come from [`ScreenEncoder::encode_gpu`] with the capture's picture rather
    /// than from [`ScreenEncoder::update`] and [`ScreenEncoder::encode`].
    fn wants_gpu_picture(&self) -> bool {
        false
    }
    /// Whether the encoder reaches the picture itself, where the capture is (an agent's encoder
    /// across the agent link, see `link`): it is given neither changed areas from memory nor the
    /// capture's picture on the GPU, and every frame comes from [`ScreenEncoder::encode`].
    fn holds_its_picture(&self) -> bool {
        false
    }
    /// The next frame is a key frame (a new surface, a redraw).
    fn request_key_frame(&mut self);
    /// Whether a change of quality step costs a key frame (OpenH264: always; a GPU encoder that
    /// does not sharpen an unchanged picture with an ordinary frame: too).
    fn step_change_needs_key_frame(&self) -> bool;
    /// How much coarser than its step's quantiser motion frames are to be (rate control). Ignored
    /// by encoders whose quantiser is not chosen per frame.
    fn set_motion_offset(&mut self, _offset: u8) {}
    /// Encodes the whole picture at `quality`. `timestamp` is the time since the stream began.
    /// An empty frame means the encoder gave nothing (nothing is then sent).
    fn encode(&mut self, quality: Quality, timestamp: Duration) -> Result<Encoded, EncodeError>;
    /// Encodes `picture`, the capture's picture on the GPU, at `quality`.
    fn encode_gpu(&mut self, quality: Quality, timestamp: Duration, picture: GpuFrame<'_>) -> Result<Encoded, EncodeError> {
        let _ = (quality, timestamp, picture);
        Err(EncodeError("this encoder takes no GPU pictures".into()))
    }
}

/// The encoder for a desktop of `width` x `height`, as [`EncoderPreference`] says: the platform's
/// GPU encoder on `device` (the capture's) with the capture's pictures, or with pictures from
/// memory when there is no device; OpenH264 when none can be set up.
pub fn open_encoder(
    width: u32,
    height: u32,
    device: Option<&GpuDevice>,
    preference: EncoderPreference,
) -> Result<Box<dyn ScreenEncoder>, EncodeError> {
    let choice = match preference {
        EncoderPreference::Auto if device.is_some() => Some(EncoderChoice::Auto),
        EncoderPreference::Auto | EncoderPreference::Cpu => None,
        EncoderPreference::HardwareOnly => Some(EncoderChoice::HardwareOnly),
    };
    gpu_or_openh264(choice.map(|choice| GpuScreenEncoder::open(width, height, device, choice)), width, height)
}

/// The GPU encoder that was set up, else OpenH264: whatever kept the GPU encoder from being set up
/// (none on this OS, none on this machine, a device that cannot process video, a failure).
fn gpu_or_openh264(
    gpu: Option<Result<GpuScreenEncoder, rmstsc_platform::encode::EncodeError>>,
    width: u32,
    height: u32,
) -> Result<Box<dyn ScreenEncoder>, EncodeError> {
    match gpu {
        Some(Ok(encoder)) => return Ok(Box::new(encoder)),
        None | Some(Err(rmstsc_platform::encode::EncodeError::NotSupported)) => {}
        Some(Err(error)) => warn!(%error, "no GPU H.264 encoder; encoding with OpenH264 on the CPU"),
    }
    Ok(Box::new(OpenH264Encoder::new(width, height)?))
}

/// Whether the GPU's own H.264 encoder can be set up here (for a picture of `width` x `height`
/// from memory).
pub fn hardware_encoder_available(width: u32, height: u32) -> Result<(), String> {
    GpuEncoder::for_memory(width, height, EncoderChoice::HardwareOnly).map(drop).map_err(|e| e.to_string())
}

/// The platform's GPU encoder, its quantiser chosen per frame.
pub struct GpuScreenEncoder {
    encoder: GpuEncoder,
    /// The step of the last frame the client got; `None` when the next must be a key frame.
    current: Option<Quality>,
    motion_offset: u8,
}

impl GpuScreenEncoder {
    pub fn open(
        width: u32,
        height: u32,
        device: Option<&GpuDevice>,
        choice: EncoderChoice,
    ) -> Result<Self, rmstsc_platform::encode::EncodeError> {
        let encoder = match device {
            Some(device) => GpuEncoder::for_capture(device, width, height, choice)?,
            None => GpuEncoder::for_memory(width, height, choice)?,
        };
        info!(encoder = %encoder.info(), details = ?encoder.info(), "H.264 encoder");
        Ok(Self { encoder, current: None, motion_offset: 0 })
    }

    fn qp(&self, quality: Quality) -> u8 {
        match quality {
            Quality::Motion => GPU_MOTION_QP.saturating_add(self.motion_offset).min(GPU_MAX_QP),
            Quality::Sharp => GPU_SHARP_QP,
        }
    }

    fn encode_picture(&mut self, quality: Quality, picture: Option<GpuFrame<'_>>) -> Result<Encoded, EncodeError> {
        let switch = self.current.is_some_and(|current| current != quality) && self.step_change_needs_key_frame();
        let key = self.current.is_none() || switch;
        let qp = self.qp(quality);
        let frame = self.encoder.encode(picture, key, qp).map_err(|e| EncodeError(e.to_string()))?;
        if !frame.data.is_empty() {
            self.current = Some(quality);
        }
        Ok(Encoded { data: frame.data, key: frame.key, took: frame.convert + frame.encode })
    }
}

impl ScreenEncoder for GpuScreenEncoder {
    fn size(&self) -> (u32, u32) {
        self.encoder.size()
    }

    fn describe(&self) -> EncoderDescription {
        let info = self.encoder.info();
        EncoderDescription { name: info.to_string(), hardware: info.hardware, gpu_input: info.gpu_input }
    }

    fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        self.encoder.update(rect, bgra)
    }

    fn wants_gpu_picture(&self) -> bool {
        self.encoder.info().gpu_input
    }

    fn request_key_frame(&mut self) {
        self.current = None;
    }

    fn step_change_needs_key_frame(&self) -> bool {
        !self.encoder.info().refines_still_picture
    }

    fn set_motion_offset(&mut self, offset: u8) {
        self.motion_offset = offset;
    }

    fn encode(&mut self, quality: Quality, _timestamp: Duration) -> Result<Encoded, EncodeError> {
        self.encode_picture(quality, None)
    }

    fn encode_gpu(&mut self, quality: Quality, _timestamp: Duration, picture: GpuFrame<'_>) -> Result<Encoded, EncodeError> {
        self.encode_picture(quality, Some(picture))
    }
}

/// OpenH264 on the CPU: the picture, and two encoders, one per [`Quality`].
pub struct OpenH264Encoder {
    picture: Picture,
    motion: Encoder,
    sharp: Encoder,
    /// The encoder whose last frame the client decoded; `None` when the next frame must be a key
    /// frame whichever encoder makes it.
    current: Option<Quality>,
}

impl OpenH264Encoder {
    pub fn new(width: u32, height: u32) -> Result<Self, EncodeError> {
        if !encodable(width, height) {
            return Err(EncodeError(format!("{width}x{height} is larger than OpenH264 encodes")));
        }
        let make = |quality| {
            Encoder::with_api_config(OpenH264API::from_source(), config(quality)).map_err(|e| EncodeError(e.to_string()))
        };
        Ok(Self { picture: Picture::new(width, height), motion: make(Quality::Motion)?, sharp: make(Quality::Sharp)?, current: None })
    }

    #[cfg(test)]
    fn picture(&self) -> &Picture {
        &self.picture
    }
}

impl ScreenEncoder for OpenH264Encoder {
    fn size(&self) -> (u32, u32) {
        self.picture.size()
    }

    fn describe(&self) -> EncoderDescription {
        EncoderDescription { name: "OpenH264 (CPU)".into(), hardware: false, gpu_input: false }
    }

    fn step_change_needs_key_frame(&self) -> bool {
        true
    }

    fn update(&mut self, rect: Rect, bgra: &[u8]) -> bool {
        self.picture.write_bgra(rect, bgra)
    }

    fn request_key_frame(&mut self) {
        self.current = None;
    }

    fn encode(&mut self, quality: Quality, timestamp: Duration) -> Result<Encoded, EncodeError> {
        let picture = &self.picture;
        let switch = self.current != Some(quality);
        let encoder = match quality {
            Quality::Motion => &mut self.motion,
            Quality::Sharp => &mut self.sharp,
        };
        if switch {
            // A no-op before the encoder's first frame, which is a key frame anyway.
            encoder.force_intra_frame();
        }
        let started = Instant::now();
        let millis = u64::try_from(timestamp.as_millis()).unwrap_or(u64::MAX);
        let stream = encoder
            .encode_at(&picture.yuv(), openh264::Timestamp::from_millis(millis))
            .map_err(|e| EncodeError(e.to_string()))?;
        let key = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        let data = stream.to_vec();
        let took = started.elapsed();
        if !data.is_empty() {
            self.current = Some(quality);
        }
        Ok(Encoded { data, key, took })
    }
}

fn config(quality: Quality) -> EncoderConfig {
    let base = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        // Every frame handed over must come out: the regions it carries would be lost otherwise.
        .skip_frames(false)
        // Key frames only when asked for; the client asks again when it loses track.
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        .max_frame_rate(FrameRate::from_hz(30.0))
        // Not supported for screen content: OpenH264 turns them off itself, with a line on stdout.
        .adaptive_quantization(false)
        .background_detection(false)
        .vui(VuiConfig::bt709_full());
    match quality {
        Quality::Motion => base
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(MOTION_BITRATE))
            .qp(QpRange::new(MOTION_QP.0, MOTION_QP.1)),
        Quality::Sharp => base
            .rate_control_mode(RateControlMode::Quality)
            .bitrate(BitRate::from_bps(SHARP_BITRATE))
            .qp(QpRange::new(SHARP_QP.0, SHARP_QP.1)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource as _;

    use super::*;

    /// A BGRA buffer of `width` x `height` from a function of the pixel position giving RGB.
    fn bgra(width: u32, height: u32, rgb: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).flat_map(|(x, y)| {
            let [r, g, b] = rgb(x, y);
            [b, g, r, 0xFF]
        })
        .collect()
    }

    /// MS-RDPEGFX 3.3.8.3.1's YUV to RGB (BT.709, full range), as the client applies it.
    fn to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
        let (y, cb, cr) = (f64::from(y), f64::from(u) - 128.0, f64::from(v) - 128.0);
        let clamp = |x: f64| x.round().clamp(0.0, 255.0) as u8;
        [clamp(y + 1.5748 * cr), clamp(y - 0.1873 * cb - 0.4681 * cr), clamp(y + 1.8556 * cb)]
    }

    /// Black text on white: pseudo-random 1-pixel strokes in 8 x 12 cells, like small glyphs.
    fn text(x: u32, y: u32) -> [u8; 3] {
        let cell = (x / 8).wrapping_mul(7919) ^ (y / 12).wrapping_mul(104_729);
        let bit = (cell.wrapping_mul(2_654_435_761) >> ((x % 8) + 8 * (y % 3))) & 1;
        if bit == 1 && x % 8 != 7 && y % 12 < 9 { [0, 0, 0] } else { [255, 255, 255] }
    }

    #[test]
    fn the_coded_size_is_whole_macroblocks_and_openh264s_limits_are_kept() {
        assert_eq!(coded_size(2560, 1600), (2560, 1600));
        assert_eq!(coded_size(2880, 1800), (2880, 1808));
        assert_eq!(coded_size(1365, 767), (1376, 768));
        assert!(encodable(2560, 1600) && encodable(2880, 1800) && encodable(3840, 2160) && encodable(1600, 2560));
        assert!(!encodable(5120, 1440) && !encodable(3840, 2400) && !encodable(0, 100));
    }

    #[test]
    fn rectangles_are_widened_to_whole_colour_blocks_except_at_an_odd_edge() {
        assert_eq!(even(Rect::new(3, 5, 4, 2), 100, 100), Rect::new(2, 4, 6, 4));
        assert_eq!(even(Rect::new(95, 0, 10, 3), 99, 99), Rect::new(94, 0, 5, 4), "the odd right edge stays");
        assert_eq!(even(Rect::new(0, 97, 4, 10), 99, 99), Rect::new(0, 96, 4, 3), "the odd bottom edge stays");
        assert!(even(Rect::new(200, 0, 4, 4), 100, 100).is_empty());
    }

    #[test]
    fn colours_come_back_through_the_clients_bt709_full_range_transform() {
        let colours: Vec<[u8; 3]> = vec![
            [0, 0, 0],
            [255, 255, 255],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [0x20, 0x40, 0x80],
            [0xF0, 0xD0, 0x30],
            [0x90, 0x60, 0x30],
            [128, 128, 128],
        ];
        // One flat 2 x 2 block per colour, so chroma subsampling loses nothing.
        let width = u32::try_from(colours.len()).unwrap() * 2;
        let mut picture = Picture::new(width, 2);
        assert!(picture.write_bgra(Rect::new(0, 0, width, 2), &bgra(width, 2, |x, _| colours[(x / 2) as usize])));
        let (coded_width, _) = picture.coded_size();
        let (y, u, v) = picture.planes();
        for (i, colour) in colours.iter().enumerate() {
            let back = to_rgb(y[i * 2], u[i], v[i]);
            for c in 0..3 {
                assert!(back[c].abs_diff(colour[c]) <= 1, "{colour:?} came back as {back:?}");
            }
            // All four luma samples of the block agree.
            assert_eq!(y[i * 2 + 1], y[i * 2]);
            assert_eq!(y[coded_width as usize + i * 2], y[i * 2]);
        }
    }

    #[test]
    fn writing_an_area_changes_only_that_area_and_the_padding_follows_the_edges() {
        // 30 x 21: coded 32 x 32, an odd bottom edge.
        let mut picture = Picture::new(30, 21);
        assert!(picture.write_bgra(Rect::new(0, 0, 30, 21), &bgra(30, 21, |x, y| [(x * 8) as u8, (y * 12) as u8, 0])));
        let before = picture.planes().0.to_vec();
        let (stride, rows) = (32usize, 32usize);
        // Right padding repeats the last column, bottom padding the last row.
        for row in 0..21 {
            assert!(before[row * stride + 30..row * stride + 32].iter().all(|p| *p == before[row * stride + 29]));
        }
        for row in 21..rows {
            assert_eq!(before[row * stride..][..stride], before[20 * stride..][..stride]);
        }
        // A white square in the middle changes only its own pixels.
        assert!(picture.write_bgra(Rect::new(10, 6, 4, 4), &bgra(4, 4, |_, _| [255, 255, 255])));
        let after = picture.planes().0;
        for row in 0..rows {
            for col in 0..stride {
                let inside = (10..14).contains(&col) && (6..10).contains(&row);
                assert_eq!(after[row * stride + col] != before[row * stride + col], inside && before[row * stride + col] != 255, "({col}, {row})");
            }
        }
        // Rectangles that are not on whole colour blocks, or do not match their data, are refused.
        assert!(!picture.write_bgra(Rect::new(1, 0, 4, 4), &[0; 64]));
        assert!(!picture.write_bgra(Rect::new(0, 0, 4, 4), &[0; 63]));
        assert!(!picture.write_bgra(Rect::new(28, 0, 4, 2), &[0; 32]), "past the desktop");
    }

    /// Mean and largest absolute difference of the luma of `decoded` against `picture`, inside
    /// the desktop.
    fn luma_error(picture: &Picture, decoded: &[u8], stride: usize) -> (f64, u8) {
        let (width, height) = picture.size();
        let (coded_width, _) = picture.coded_size();
        let (mut sum, mut max) = (0u64, 0u8);
        for row in 0..height as usize {
            for col in 0..width as usize {
                let d = picture.planes().0[row * coded_width as usize + col].abs_diff(decoded[row * stride + col]);
                sum += u64::from(d);
                max = max.max(d);
            }
        }
        (sum as f64 / f64::from(width * height), max)
    }

    #[test]
    fn frames_decode_to_the_picture_and_the_sharp_step_is_sharper_than_motion() {
        let (width, height) = (200, 120);
        let mut h264 = OpenH264Encoder::new(width, height).unwrap();
        assert!(h264.update(Rect::new(0, 0, width, height), &bgra(width, height, text)));
        let mut picture = Picture::new(width, height);
        assert!(picture.write_bgra(Rect::new(0, 0, width, height), &bgra(width, height, text)));
        assert_eq!(h264.picture().planes(), picture.planes(), "the encoder keeps what it was given");
        let mut decoder = Decoder::new().unwrap();
        let mut decode = |data: &[u8]| {
            let frame = decoder.decode(data).unwrap().expect("a picture per frame");
            assert_eq!(frame.dimensions(), (208, 128), "the coded size: whole macroblocks");
            (frame.y().to_vec(), frame.strides().0)
        };

        let motion = h264.encode(Quality::Motion, Duration::ZERO).unwrap();
        assert!(motion.key, "the first frame is a key frame");
        let (y, stride) = decode(&motion.data);
        let (motion_mean, motion_max) = luma_error(&picture, &y, stride);

        let sharp = h264.encode(Quality::Sharp, Duration::from_millis(400)).unwrap();
        assert!(sharp.key, "changing step starts with a key frame");
        let (y, stride) = decode(&sharp.data);
        let (sharp_mean, sharp_max) = luma_error(&picture, &y, stride);
        println!(
            "text 200x120: motion {} bytes, mean {motion_mean:.2} max {motion_max}; sharp {} bytes, mean {sharp_mean:.2} max {sharp_max}",
            motion.data.len(),
            sharp.data.len()
        );
        assert!(sharp_mean < motion_mean, "sharp {sharp_mean:.2} is closer than motion {motion_mean:.2}");
        assert!(sharp_mean <= 1.0, "sharp text is close to the screen: mean {sharp_mean:.2}");
        assert!(motion_mean <= 12.0, "motion text is still readable: mean {motion_mean:.2}");

        // The same step again is not a key frame; going back to motion is.
        let again = h264.encode(Quality::Sharp, Duration::from_millis(450)).unwrap();
        assert!(!again.key);
        decode(&again.data);
        let back = h264.encode(Quality::Motion, Duration::from_millis(500)).unwrap();
        assert!(back.key);
        decode(&back.data);
        // And a key frame on request.
        h264.request_key_frame();
        let asked = h264.encode(Quality::Motion, Duration::from_millis(550)).unwrap();
        assert!(asked.key);
        decode(&asked.data);
    }

    #[test]
    fn the_cpu_encoder_is_chosen_for_pictures_in_memory_unless_the_gpu_is_asked_for() {
        // `Auto` without a capture on the GPU, and `Cpu`: OpenH264, whose changes of step are key
        // frames.
        for preference in [EncoderPreference::Auto, EncoderPreference::Cpu] {
            let encoder = open_encoder(320, 240, None, preference).unwrap();
            assert_eq!(encoder.describe().name, "OpenH264 (CPU)", "{preference:?}");
            assert!(encoder.step_change_needs_key_frame() && !encoder.wants_gpu_picture());
        }
        // `HardwareOnly`: the GPU's encoder where there is one, OpenH264 otherwise.
        let encoder = open_encoder(320, 240, None, EncoderPreference::HardwareOnly).unwrap();
        let description = encoder.describe();
        assert_eq!(description.hardware, hardware_encoder_available(320, 240).is_ok(), "{description:?}");
        assert!(!description.gpu_input, "pictures from memory");
    }

    /// Whatever keeps the GPU encoder from being set up, the screen is encoded with OpenH264: on
    /// an OS without one, on a machine without a GPU (the capture's device then cannot process
    /// video, as on CI's runners), and when setting it up fails.
    #[test]
    fn the_server_encodes_with_openh264_when_the_gpu_encoder_cannot_be_set_up() {
        use rmstsc_platform::encode::EncodeError as GpuError;
        let refusals = [
            None,
            Some(GpuError::NotSupported),
            Some(GpuError::Unavailable("no hardware encoder".into())),
            Some(GpuError::NoVideoDevice("the Direct3D 11 device has no video device".into())),
            Some(GpuError::Failed("device removed".into())),
        ];
        for refusal in refusals {
            let encoder = gpu_or_openh264(refusal.clone().map(Err), 320, 240).unwrap();
            assert_eq!(encoder.describe().name, "OpenH264 (CPU)", "{refusal:?}");
            assert!(!encoder.describe().hardware, "{refusal:?}");
        }
    }

    /// The GPU's encoder with the quantiser per frame: a change of step is an ordinary frame where
    /// the encoder sharpens that way, a key frame comes on request, and rate control's offset
    /// makes motion frames smaller. Skipped where there is no hardware encoder.
    #[test]
    fn the_gpu_encoder_changes_quality_without_key_frames_and_follows_the_motion_offset() {
        let (width, height) = (320, 240);
        let mut encoder = match GpuScreenEncoder::open(width, height, None, EncoderChoice::HardwareOnly) {
            Ok(encoder) => encoder,
            Err(
                error @ (rmstsc_platform::encode::EncodeError::NotSupported
                | rmstsc_platform::encode::EncodeError::Unavailable(_)
                | rmstsc_platform::encode::EncodeError::NoVideoDevice(_)),
            ) => {
                eprintln!("SKIPPED: no hardware H.264 encoder here: {error}");
                return;
            }
            Err(error) => panic!("the hardware encoder failed: {error}"),
        };
        assert!(encoder.update(Rect::new(0, 0, width, height), &bgra(width, height, text)));
        let first = encoder.encode(Quality::Sharp, Duration::ZERO).unwrap();
        assert!(first.key, "the first frame is a key frame");
        let refines = !encoder.step_change_needs_key_frame();
        let frame = |encoder: &mut GpuScreenEncoder, shift: u32, quality| {
            assert!(encoder.update(Rect::new(0, 0, width, height), &bgra(width, height, |x, y| text(x + shift, y))));
            encoder.encode(quality, Duration::ZERO).unwrap()
        };
        let motion = frame(&mut encoder, 8, Quality::Motion);
        assert_eq!(motion.key, !refines, "into motion");
        let sharp = frame(&mut encoder, 8, Quality::Sharp);
        assert_eq!(sharp.key, !refines, "out of motion");
        encoder.request_key_frame();
        assert!(frame(&mut encoder, 8, Quality::Sharp).key, "a key frame on request");
        frame(&mut encoder, 16, Quality::Motion);
        let plain = frame(&mut encoder, 24, Quality::Motion);
        encoder.set_motion_offset(12);
        let coarse = frame(&mut encoder, 32, Quality::Motion);
        println!("refines {refines}; motion frame {} bytes, with offset 12 {} bytes", plain.data.len(), coarse.data.len());
        assert!(coarse.data.len() < plain.data.len(), "a coarser motion frame is smaller");
    }

    /// Encode time and frame sizes on this machine. Run with
    /// `cargo test --release -p rmstsc-server --lib encode_speed -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check; run by hand in a release build"]
    fn encode_speed() {
        // The real screen where one can be captured, cut to size; desktop-like text otherwise.
        let screen = rmstsc_platform::capture::ScreenCapture::open().ok().and_then(|mut d| {
            let output = d.output().clone();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !d.has_image() && Instant::now() < deadline {
                let _ = d.next_frame(Duration::from_millis(200));
            }
            let whole = Rect::new(0, 0, output.width, output.height);
            d.copy_to_memory(&[whole]).ok().map(|mut v| (output.width, output.height, v.remove(0)))
        });
        match &screen {
            Some((w, h, _)) => println!("content: this machine's screen ({w}x{h}), cut to size"),
            None => println!("content: synthetic text (no screen to capture)"),
        }
        for (width, height) in [(2560u32, 1600u32), (1920, 1080), (2880, 1800)] {
            let pixels = bgra(width, height, |x, y| match &screen {
                Some((sw, sh, data)) => {
                    let at = (((y % sh) * sw + (x % sw)) * 4) as usize;
                    [data[at + 2], data[at + 1], data[at]]
                }
                None => text(x, y),
            });
            let mut h264 = OpenH264Encoder::new(width, height).unwrap();
            let started = Instant::now();
            assert!(h264.update(Rect::new(0, 0, width, height), &pixels));
            let convert = started.elapsed();
            let mut t = Duration::ZERO;
            let mut step = |h264: &mut OpenH264Encoder, quality, what: &str| {
                t += Duration::from_millis(33);
                let frame = h264.encode(quality, t).unwrap();
                println!(
                    "  {width}x{height} {what:<34} {:>7.1} ms {:>9} bytes{}",
                    frame.took.as_secs_f64() * 1000.0,
                    frame.data.len(),
                    if frame.key { " (key)" } else { "" }
                );
            };
            println!("{width}x{height}: BGRA to I420, whole picture: {:.1} ms", convert.as_secs_f64() * 1000.0);
            step(&mut h264, Quality::Motion, "motion key frame");
            step(&mut h264, Quality::Motion, "motion, nothing changed");
            // Typing: a small area changes.
            let word = Rect::new(100, 100, 64, 16);
            h264.update(word, &bgra(64, 16, |x, y| text(x + 3, y + 5)));
            step(&mut h264, Quality::Motion, "motion, 64x16 changed");
            // Scrolling: every row moves up by 24 pixels.
            let scrolled = bgra(width, height, |x, y| {
                let at = ((((y + 24) % height) * width + x) * 4) as usize;
                [pixels[at + 2], pixels[at + 1], pixels[at]]
            });
            h264.update(Rect::new(0, 0, width, height), &scrolled);
            step(&mut h264, Quality::Motion, "motion, whole screen scrolled");
            step(&mut h264, Quality::Sharp, "sharp key frame (after motion)");
            step(&mut h264, Quality::Sharp, "sharp, nothing changed");
        }
    }

    /// What a small change costs as an ordinary frame in each step, at 2560 x 1600: the evidence
    /// for `refine::SMALL_BLOCKS`. Run with
    /// `cargo test --release -p rmstsc-server --lib small_change_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check; run by hand in a release build"]
    fn small_change_cost() {
        let (width, height) = (2560u32, 1600u32);
        let screen = rmstsc_platform::capture::ScreenCapture::open().ok().and_then(|mut d| {
            let output = d.output().clone();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !d.has_image() && Instant::now() < deadline {
                let _ = d.next_frame(Duration::from_millis(200));
            }
            let whole = Rect::new(0, 0, output.width, output.height);
            d.copy_to_memory(&[whole]).ok().map(|mut v| (output.width, output.height, v.remove(0)))
        });
        match &screen {
            Some((w, h, _)) => println!("content: this machine's screen ({w}x{h}), cut to size"),
            None => println!("content: synthetic text (no screen to capture)"),
        }
        // The screen's pixel at (x, y), repeated past its edges.
        let source = |x: u32, y: u32| match &screen {
            Some((sw, sh, data)) => {
                let at = (((y % sh) * sw + (x % sw)) * 4) as usize;
                [data[at + 2], data[at + 1], data[at]]
            }
            None => text(x, y),
        };
        let pixels = bgra(width, height, source);
        // (what, rect): a text cursor, a clock, a tooltip, a quarter of the screen, all of it.
        let areas = [
            ("cursor 2x20", Rect::new(1000, 700, 2, 20)),
            ("word 64x16", Rect::new(100, 100, 64, 16)),
            ("clock 200x40", Rect::new(2300, 1550, 200, 40)),
            ("tooltip 400x300", Rect::new(800, 500, 400, 300)),
            ("window 800x600", Rect::new(600, 400, 800, 600)),
            ("quarter 1280x800", Rect::new(0, 0, 1280, 800)),
            ("whole 2560x1600", Rect::new(0, 0, 2560, 1600)),
        ];
        const ROUNDS: u32 = 6;
        for quality in [Quality::Sharp, Quality::Motion] {
            let mut h264 = OpenH264Encoder::new(width, height).unwrap();
            assert!(h264.update(Rect::new(0, 0, width, height), &pixels));
            let mut t = Duration::ZERO;
            let key = h264.encode(quality, t).unwrap();
            println!("{quality:?}: key frame {:.1} ms {} bytes", key.took.as_secs_f64() * 1000.0, key.data.len());
            for _ in 0..3 {
                t += Duration::from_millis(500);
                let same = h264.encode(quality, t).unwrap();
                println!("  {quality:?} nothing changed {:.1} ms {} bytes", same.took.as_secs_f64() * 1000.0, same.data.len());
            }
            for (what, rect) in areas {
                let (mut took, mut bytes, mut keys) = (Duration::ZERO, 0usize, 0u32);
                let mut each = Vec::new();
                for round in 0..ROUNDS {
                    // Alternate between two contents, as a blink or a ticking clock does.
                    // A cursor is a dark bar or nothing; other areas show other content.
                    let data = if rect.width <= 2 {
                        bgra(rect.width, rect.height, |x, y| if round % 2 == 0 { [0, 0, 0] } else { source(rect.x + x, rect.y + y) })
                    } else {
                        let shift = if round % 2 == 0 { 37 } else { 0 };
                        bgra(rect.width, rect.height, |x, y| source(rect.x + x + shift, rect.y + y + shift))
                    };
                    assert!(h264.update(rect, &data));
                    t += Duration::from_millis(500);
                    let frame = h264.encode(quality, t).unwrap();
                    took += frame.took;
                    bytes += frame.data.len();
                    keys += u32::from(frame.key);
                    each.push(format!("{:.0}ms/{}B", frame.took.as_secs_f64() * 1000.0, frame.data.len()));
                }
                let blocks = rect.width.div_ceil(16) * rect.height.div_ceil(16);
                println!(
                    "  {quality:?} {what:<18} {blocks:>6} blocks {:>7.1} ms {:>9} bytes per frame, {keys} key frames ({})",
                    took.as_secs_f64() * 1000.0 / f64::from(ROUNDS),
                    bytes / ROUNDS as usize,
                    each.join(" ")
                );
            }
        }
    }
}
