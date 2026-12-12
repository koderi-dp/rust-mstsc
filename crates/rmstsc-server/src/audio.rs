//! Pure audio conversion for the sound channel: whatever the capture gives (the OS mix format:
//! any rate, 1 to 8 channels, float or integer samples) to the 16-bit PCM the client accepted,
//! and the gate that keeps silence off the wire.
//!
//! Channels: mono is copied to both sides; more than two are mixed down to stereo by speaker
//! position (centre and the side and back channels at -3 dB, the LFE left out), each side scaled
//! so that it cannot clip; stereo to mono is the mean. Rate: linear interpolation, with the
//! position carried from packet to packet so packet boundaries leave no seam. Good enough for
//! speech, system sounds and video; not hi-fi (no anti-alias filter when the rate goes down).

use std::time::Duration;

use rmstsc_platform::sound::{LoopbackFormat, SampleType};

/// Speaker position bits of a channel mask (WAVEFORMATEXTENSIBLE's `dwChannelMask`).
mod speaker {
    pub const FRONT_LEFT: u32 = 0x1;
    pub const FRONT_RIGHT: u32 = 0x2;
    pub const FRONT_CENTER: u32 = 0x4;
    pub const LOW_FREQUENCY: u32 = 0x8;
    pub const BACK_LEFT: u32 = 0x10;
    pub const BACK_RIGHT: u32 = 0x20;
    pub const FRONT_LEFT_OF_CENTER: u32 = 0x40;
    pub const FRONT_RIGHT_OF_CENTER: u32 = 0x80;
    pub const BACK_CENTER: u32 = 0x100;
    pub const SIDE_LEFT: u32 = 0x200;
    pub const SIDE_RIGHT: u32 = 0x400;
}

/// The positions of `channels` channels: from the mask where it names enough of them, otherwise
/// the usual order (front left, front right, centre, LFE, back left, back right, side left, side
/// right).
fn positions(channels: u16, mask: u32) -> Vec<u32> {
    let from_mask: Vec<u32> = (0..32).map(|bit| 1u32 << bit).filter(|b| mask & b != 0).collect();
    let usual = [
        speaker::FRONT_LEFT,
        speaker::FRONT_RIGHT,
        speaker::FRONT_CENTER,
        speaker::LOW_FREQUENCY,
        speaker::BACK_LEFT,
        speaker::BACK_RIGHT,
        speaker::SIDE_LEFT,
        speaker::SIDE_RIGHT,
    ];
    let source: &[u32] = if from_mask.len() >= usize::from(channels) { &from_mask } else { &usual };
    (0..usize::from(channels)).map(|i| source.get(i).copied().unwrap_or(0)).collect()
}

/// How much of each source channel goes to the left and the right output.
fn stereo_weights(channels: u16, mask: u32) -> Vec<(f32, f32)> {
    const HALF_POWER: f32 = core::f32::consts::FRAC_1_SQRT_2;
    if channels == 1 {
        return vec![(1.0, 1.0)];
    }
    let mut weights: Vec<(f32, f32)> = positions(channels, mask)
        .into_iter()
        .map(|p| match p {
            speaker::FRONT_LEFT | speaker::FRONT_LEFT_OF_CENTER => (1.0, 0.0),
            speaker::FRONT_RIGHT | speaker::FRONT_RIGHT_OF_CENTER => (0.0, 1.0),
            speaker::FRONT_CENTER | speaker::BACK_CENTER => (HALF_POWER, HALF_POWER),
            speaker::BACK_LEFT | speaker::SIDE_LEFT => (HALF_POWER, 0.0),
            speaker::BACK_RIGHT | speaker::SIDE_RIGHT => (0.0, HALF_POWER),
            // The LFE and positions without a side (top speakers and the like) are left out.
            _ => (0.0, 0.0),
        })
        .collect();
    let (left, right) = weights.iter().fold((0.0f32, 0.0f32), |(l, r), w| (l + w.0, r + w.1));
    for w in &mut weights {
        w.0 /= left.max(1.0);
        w.1 /= right.max(1.0);
    }
    weights
}

fn sample(bytes: &[u8], kind: SampleType) -> f32 {
    match kind {
        SampleType::F32 => {
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // A NaN or infinity would spread to every channel it is mixed into.
            if value.is_finite() { value } else { 0.0 }
        }
        SampleType::I16 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32_768.0,
        SampleType::I24 => (i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) >> 8) as f32 / 8_388_608.0,
        SampleType::I32 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32 / 2_147_483_648.0,
    }
}

fn to_i16(value: f32) -> i16 {
    // NaN becomes 0 (`as` saturates and maps NaN to 0).
    (value * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16
}

/// Converts captured packets to 16-bit PCM at `rate` with `channels` (1 or 2), keeping the
/// resampler's position between packets.
#[derive(Debug)]
pub struct Converter {
    from: LoopbackFormat,
    to_channels: usize,
    weights: Vec<(f32, f32)>,
    /// Input frames per output frame.
    step: f64,
    /// Where the next output frame lies, in input frames after `last` (0 is `last` itself).
    position: f64,
    /// The last input frame of the previous packet, in the output's channels.
    last: Vec<f32>,
}

impl Converter {
    pub fn new(from: LoopbackFormat, to_rate: u32, to_channels: u16) -> Self {
        let to_channels = usize::from(to_channels.clamp(1, 2));
        Self {
            from,
            to_channels,
            weights: stereo_weights(from.channels, from.channel_mask),
            step: f64::from(from.sample_rate) / f64::from(to_rate.max(1)),
            // The first output frame is the first input frame.
            position: 1.0,
            last: vec![0.0; to_channels],
        }
    }

    /// Starts afresh, as after a gap in the input.
    pub fn reset(&mut self) {
        self.position = 1.0;
        self.last.iter_mut().for_each(|s| *s = 0.0);
    }

    /// Mixes one input frame to the output's channels.
    fn mix(&self, frame: &[u8], out: &mut [f32; 2]) {
        let bytes = self.from.sample.bytes();
        let (mut left, mut right) = (0.0f32, 0.0f32);
        for (i, (wl, wr)) in self.weights.iter().enumerate() {
            let s = sample(&frame[i * bytes..], self.from.sample);
            left += s * wl;
            right += s * wr;
        }
        if self.to_channels == 1 {
            out[0] = if self.from.channels == 1 { left } else { (left + right) / 2.0 };
        } else {
            *out = [left, right];
        }
    }

    /// Appends the conversion of `data` (whole frames in the capture's format; a trailing partial
    /// frame is ignored) to `out`, as little-endian 16-bit samples.
    pub fn convert(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let frame_bytes = self.from.frame_bytes();
        if frame_bytes == 0 {
            return;
        }
        let frames: Vec<[f32; 2]> = data
            .chunks_exact(frame_bytes)
            .map(|frame| {
                let mut mixed = [0.0; 2];
                self.mix(frame, &mut mixed);
                mixed
            })
            .collect();
        if frames.is_empty() {
            return;
        }
        let n = frames.len() as f64;
        let channels = self.to_channels;
        // Input frame `k` of this packet is at position `k + 1`; position 0 is `last`.
        let at = |k: usize, c: usize| if k == 0 { self.last[c] } else { frames[k - 1][c] };
        let mut position = self.position;
        out.reserve(((n / self.step) as usize + 1) * channels * 2);
        while position <= n {
            let k = position.floor() as usize;
            let frac = (position - k as f64) as f32;
            for c in 0..channels {
                let a = at(k, c);
                let value = if frac == 0.0 { a } else { a + (at(k + 1, c) - a) * frac };
                out.extend_from_slice(&to_i16(value).to_le_bytes());
            }
            position += self.step;
        }
        self.position = position - n;
        if let Some(final_frame) = frames.last() {
            self.last.copy_from_slice(&final_frame[..channels]);
        }
    }
}

/// Keeps silence off the wire: audible packets pass, and silent ones only during `tail` after the
/// last audible packet (so short pauses inside a sound keep the client's playback steady). After
/// that nothing is sent until there is something to hear; the sound channel needs no stream of
/// silent packets (MS-RDPEA has no keep-alive for waves; the client plays silence when no wave
/// comes).
#[derive(Debug)]
pub struct SilenceGate {
    tail: Duration,
    quiet: Duration,
}

impl SilenceGate {
    /// Closed until the first audible packet.
    pub fn new(tail: Duration) -> Self {
        Self { tail, quiet: tail.saturating_add(Duration::from_nanos(1)) }
    }

    /// Whether a packet of `duration` is sent.
    pub fn admit(&mut self, audible: bool, duration: Duration) -> bool {
        if audible {
            self.quiet = Duration::ZERO;
            return true;
        }
        self.quiet = self.quiet.saturating_add(duration);
        self.quiet <= self.tail
    }
}

/// Whether 16-bit PCM holds anything but digital silence.
pub fn audible(pcm: &[u8]) -> bool {
    pcm.iter().any(|b| *b != 0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn format(rate: u32, channels: u16, sample: SampleType, mask: u32) -> LoopbackFormat {
        LoopbackFormat { sample_rate: rate, channels, sample, channel_mask: mask }
    }

    fn f32_frames(frames: &[&[f32]]) -> Vec<u8> {
        frames.iter().flat_map(|f| f.iter().flat_map(|s| s.to_le_bytes())).collect()
    }

    fn samples(pcm: &[u8]) -> Vec<i16> {
        pcm.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect()
    }

    #[test]
    fn float_stereo_at_the_same_rate_becomes_16_bit() {
        let mut c = Converter::new(format(48_000, 2, SampleType::F32, 0x3), 48_000, 2);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[0.5, -0.5], &[1.0, -1.0], &[2.0, f32::NAN]]), &mut out);
        assert_eq!(samples(&out), [16_384, -16_384, 32_767, -32_767, 32_767, 0], "rounded, clipped, NaN silent");
    }

    #[test]
    fn integer_samples_of_every_width_are_read() {
        for (kind, bytes) in [
            (SampleType::I16, 0x4000i16.to_le_bytes().to_vec()),
            (SampleType::I24, vec![0x00, 0x00, 0x40]),
            (SampleType::I32, 0x4000_0000i32.to_le_bytes().to_vec()),
            (SampleType::F32, 0.5f32.to_le_bytes().to_vec()),
        ] {
            let mut c = Converter::new(format(48_000, 1, kind, 0), 48_000, 1);
            let mut out = Vec::new();
            c.convert(&bytes, &mut out);
            assert_eq!(samples(&out), [16_384], "{kind:?}");
        }
        let mut c = Converter::new(format(48_000, 1, SampleType::I24, 0), 48_000, 1);
        let mut out = Vec::new();
        c.convert(&[0x00, 0x00, 0xC0], &mut out);
        assert_eq!(samples(&out), [-16_384], "negative 24-bit");
    }

    #[test]
    fn mono_goes_to_both_sides_and_stereo_to_mono_is_the_mean() {
        let mut c = Converter::new(format(48_000, 1, SampleType::F32, 0), 48_000, 2);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[0.25]]), &mut out);
        assert_eq!(samples(&out), [8_192, 8_192]);
        let mut c = Converter::new(format(48_000, 2, SampleType::F32, 0x3), 48_000, 1);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[0.5, 0.0]]), &mut out);
        assert_eq!(samples(&out), [8_192]);
    }

    #[test]
    fn surround_is_mixed_down_by_position_without_clipping() {
        // 5.1 (FL FR FC LFE BL BR): only the left channels carry sound.
        let mask = 0x3F;
        let mut c = Converter::new(format(48_000, 6, SampleType::F32, mask), 48_000, 2);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[1.0, 0.0, 0.0, 1.0, 0.0, 0.0], &[0.0, 0.0, 1.0, 0.0, 0.0, 0.0], &[1.0, 1.0, 1.0, 1.0, 1.0, 1.0]]), &mut out);
        let s = samples(&out);
        let full_scale_share = (32_767.0 / (1.0 + 2.0 * core::f32::consts::FRAC_1_SQRT_2)).round() as i16;
        assert_eq!((s[0], s[1]), (full_scale_share, 0), "front left only, LFE left out");
        assert_eq!(s[2], s[3], "the centre is in the middle");
        assert_eq!((s[4], s[5]), (32_767, 32_767), "everything at full scale does not clip");
        // A mask that names fewer positions than there are channels: the usual order is used.
        let mut c = Converter::new(format(48_000, 4, SampleType::F32, 0x3), 48_000, 2);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[0.0, 0.0, 0.0, 1.0]]), &mut out);
        assert_eq!(samples(&out), [0, 0], "the fourth channel is the LFE");
    }

    #[test]
    fn rates_are_converted_with_the_right_number_of_frames_across_packets() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000), (22_050, 48_000), (48_000, 48_000)] {
            let mut c = Converter::new(format(from, 2, SampleType::F32, 0x3), to, 2);
            let mut out = Vec::new();
            // One second in packets of 10 ms (and a ragged last one).
            let frame = f32_frames(&[&[0.25, -0.25]]);
            let mut left = from;
            while left > 0 {
                let n = left.min(from / 100 + 7);
                c.convert(&frame.repeat(n as usize), &mut out);
                left -= n;
            }
            let frames = out.len() / 4;
            assert!(frames.abs_diff(to as usize) <= 2, "{from} -> {to}: {frames} frames");
            // After the first frame (which starts from silence when the rates differ), a constant
            // stays constant: no seam at the packet boundaries.
            let s = samples(&out);
            assert!(s[2..].chunks(2).all(|f| f == [8_192, -8_192]), "{from} -> {to}");
        }
    }

    #[test]
    fn a_ramp_is_interpolated() {
        // 1 kHz to 2 kHz: every second output frame lies halfway between two input frames.
        let mut c = Converter::new(format(1_000 * 8, 1, SampleType::F32, 0), 2_000 * 8, 1);
        let mut out = Vec::new();
        c.convert(&f32_frames(&[&[0.0], &[0.5]]), &mut out);
        c.convert(&f32_frames(&[&[1.0]]), &mut out);
        assert_eq!(samples(&out), [0, 8_192, 16_384, 24_575, 32_767]);
    }

    #[test]
    fn silence_stops_after_its_tail_and_sound_opens_the_gate_at_once() {
        let ten = Duration::from_millis(10);
        let mut gate = SilenceGate::new(Duration::from_millis(30));
        assert!(!gate.admit(false, ten), "silence at the start is not sent");
        assert!(gate.admit(true, ten));
        assert!(gate.admit(false, ten));
        assert!(gate.admit(false, ten));
        assert!(gate.admit(false, ten), "30 ms of tail");
        assert!(!gate.admit(false, ten));
        assert!(!gate.admit(false, ten));
        assert!(gate.admit(true, ten), "sound again");
        assert!(gate.admit(false, ten));
        assert!(audible(&[0, 0, 1, 0]));
        assert!(!audible(&[0, 0, 0, 0]));
    }
}
