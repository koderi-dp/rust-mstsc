//! What this machine plays, captured for the standalone server (plan 5 task 5). Windows: WASAPI
//! loopback capture of the default output device, event driven, in the audio engine's own mix
//! format (the server converts it to what the client takes). Every other OS: `Unsupported`.
//!
//! A capture belongs to the thread that opened it (Windows: its COM objects live in that thread's
//! apartment), so [`LoopbackCapture`] is not `Send`: open it on the thread that reads it.

use std::fmt;
use std::time::Duration;

/// How one sample is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleType {
    /// 32-bit IEEE float, -1.0 to 1.0 (the Windows audio engine's usual mix format).
    F32,
    /// Signed 16-bit integer.
    I16,
    /// Signed 24-bit integer in three bytes.
    I24,
    /// Signed 32-bit integer (also 24 valid bits in 32, which are left-justified).
    I32,
}

impl SampleType {
    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
        }
    }
}

/// The format captured samples come in: interleaved frames of `channels` samples, little-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopbackFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample: SampleType,
    /// Which speaker each channel is, in order (`SPEAKER_FRONT_LEFT` = 0x1 and so on, as
    /// WAVEFORMATEXTENSIBLE has it); 0 when not given (then the usual order is assumed).
    pub channel_mask: u32,
}

impl LoopbackFormat {
    /// Bytes per frame (one sample of every channel).
    pub fn frame_bytes(&self) -> usize {
        self.sample.bytes() * usize::from(self.channels)
    }

    /// The format from the fields of a WAVEFORMATEX(TENSIBLE): `tag` is `wFormatTag`; for
    /// WAVE_FORMAT_EXTENSIBLE (0xFFFE), `float_subformat` says whether `SubFormat` is IEEE float
    /// (`Some(true)`), PCM (`Some(false)`) or something else (`None`). `None` for a format the
    /// server cannot convert.
    pub fn from_wave(tag: u16, channels: u16, sample_rate: u32, bits: u16, float_subformat: Option<bool>, channel_mask: u32) -> Option<Self> {
        const PCM: u16 = 1;
        const IEEE_FLOAT: u16 = 3;
        const EXTENSIBLE: u16 = 0xFFFE;
        let float = match tag {
            PCM => false,
            IEEE_FLOAT => true,
            EXTENSIBLE => float_subformat?,
            _ => return None,
        };
        let sample = match (float, bits) {
            (true, 32) => SampleType::F32,
            (false, 16) => SampleType::I16,
            (false, 24) => SampleType::I24,
            (false, 32) => SampleType::I32,
            _ => return None,
        };
        if channels == 0 || !(8_000..=384_000).contains(&sample_rate) {
            return None;
        }
        Some(Self { sample_rate, channels, sample, channel_mask: if tag == EXTENSIBLE { channel_mask } else { 0 } })
    }
}

/// Captured audio: whole frames in the capture's format.
#[derive(Debug, Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    /// The OS marked it as silence (its data is zeros then).
    pub silent: bool,
    /// The OS lost samples just before this packet (a glitch).
    pub discontinuity: bool,
    /// How old the packet's first frame was when it was read, if the OS gave its capture time.
    pub age: Option<Duration>,
}

/// What waiting for audio gave.
#[derive(Debug)]
pub enum LoopbackEvent {
    Audio(Packet),
    /// Nothing within the time given: nothing is playing, or the next packet is not due yet.
    Nothing,
    /// The default output device changed: open the capture again to follow it.
    DeviceChanged,
}

/// Why the sound cannot be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundError {
    /// No output device (none present, or all disabled).
    NoDevice,
    /// The device went away or was reconfigured (unplugged, disabled, its format changed), or the
    /// audio service stopped. Opening again may work.
    Lost,
    /// The device's mix format is one the server cannot convert.
    UnsupportedFormat,
    /// Sound capture is not implemented for this operating system.
    Unsupported,
    /// Opening the capture is still under way (a device that is only just appearing, as right
    /// after a logon). Asking again later may work.
    NotReady,
    /// Any other OS failure; `code` is an HRESULT on Windows.
    Os { context: &'static str, code: i32 },
}

impl fmt::Display for SoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDevice => f.write_str("there is no sound output device"),
            Self::Lost => f.write_str("the sound output device went away or was reconfigured"),
            Self::UnsupportedFormat => f.write_str("the sound output device's mix format is not one the server can convert"),
            Self::Unsupported => f.write_str("capturing the sound is not supported on this operating system"),
            Self::NotReady => f.write_str("the sound output device is still being opened"),
            Self::Os { context, code } => write!(f, "{context} failed (0x{code:08X})"),
        }
    }
}

impl std::error::Error for SoundError {}

/// Whether this OS can capture what it plays.
pub fn is_supported() -> bool {
    cfg!(windows)
}

/// A running capture of what the default output device plays.
pub struct LoopbackCapture {
    #[cfg(windows)]
    inner: crate::windows::sound::Loopback,
    #[cfg(not(windows))]
    _never: std::convert::Infallible,
}

impl LoopbackCapture {
    /// Starts capturing the default output device. Windows: also initializes COM on this thread
    /// (single-threaded apartment, as WASAPI asks for the first use of a device) until the capture
    /// is dropped.
    pub fn open() -> Result<Self, SoundError> {
        #[cfg(windows)]
        {
            Ok(Self { inner: crate::windows::sound::Loopback::open()? })
        }
        #[cfg(not(windows))]
        {
            Err(SoundError::Unsupported)
        }
    }

    pub fn format(&self) -> LoopbackFormat {
        #[cfg(windows)]
        {
            self.inner.format()
        }
        #[cfg(not(windows))]
        {
            match self._never {}
        }
    }

    /// The next packet, waiting up to `timeout` for one. An error ends the capture; open it again.
    pub fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        #[cfg(windows)]
        {
            self.inner.next(timeout)
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            match self._never {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_engines_usual_formats_are_understood() {
        // WAVE_FORMAT_EXTENSIBLE with the IEEE float sub-format: the Windows mix format.
        let f = LoopbackFormat::from_wave(0xFFFE, 2, 48_000, 32, Some(true), 0x3).unwrap();
        assert_eq!(f, LoopbackFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32, channel_mask: 0x3 });
        assert_eq!(f.frame_bytes(), 8);
        let f = LoopbackFormat::from_wave(1, 1, 44_100, 16, None, 0x3).unwrap();
        assert_eq!((f.sample, f.channel_mask, f.frame_bytes()), (SampleType::I16, 0, 2));
        assert_eq!(LoopbackFormat::from_wave(0xFFFE, 6, 48_000, 24, Some(false), 0x3F).unwrap().frame_bytes(), 18);
        assert_eq!(LoopbackFormat::from_wave(3, 8, 96_000, 32, None, 0).unwrap().sample, SampleType::F32);
        assert_eq!(LoopbackFormat::from_wave(1, 2, 48_000, 32, None, 0).unwrap().sample, SampleType::I32);
    }

    #[test]
    fn formats_the_server_cannot_convert_are_refused() {
        assert_eq!(LoopbackFormat::from_wave(0xFFFE, 2, 48_000, 32, None, 3), None, "unknown sub-format");
        assert_eq!(LoopbackFormat::from_wave(3, 2, 48_000, 64, None, 0), None, "64-bit float");
        assert_eq!(LoopbackFormat::from_wave(1, 2, 48_000, 8, None, 0), None, "8-bit");
        assert_eq!(LoopbackFormat::from_wave(2, 2, 48_000, 4, None, 0), None, "ADPCM");
        assert_eq!(LoopbackFormat::from_wave(1, 0, 48_000, 16, None, 0), None, "no channels");
        assert_eq!(LoopbackFormat::from_wave(1, 2, 0, 16, None, 0), None, "no rate");
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_cannot_capture_the_sound() {
        assert!(!is_supported());
        assert_eq!(LoopbackCapture::open().err(), Some(SoundError::Unsupported));
    }
}
