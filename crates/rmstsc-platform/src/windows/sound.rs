//! WASAPI loopback capture of the default output device (see `crate::sound`).
//!
//! The stream is shared-mode, event driven (supported for loopback since Windows 10 1703), in the
//! engine's mix format, with the buffer the engine chooses for its period (`hnsBufferDuration` 0,
//! which event-driven shared streams require): packets come once per engine period, 10 ms by
//! default. When nothing plays, the engine hands loopback nothing, so the wait times out.
//!
//! A stream does not follow a change of the default device by itself (Microsoft's "Stream
//! Routing"); [`Loopback::next`] looks at the default device every [`DEVICE_CHECK`] and reports a
//! change, and a removed or reconfigured device ends the capture with [`SoundError::Lost`].

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::HRESULT;

use crate::sound::{LoopbackEvent, LoopbackFormat, Packet, SoundError};

/// How often the default device is compared with the one captured.
pub const DEVICE_CHECK: Duration = Duration::from_millis(500);

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`: `GetDefaultAudioEndpoint` with no device of the kind.
const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32.cast_signed());

fn error(context: &'static str) -> impl Fn(windows::core::Error) -> SoundError {
    move |e| {
        let code = e.code();
        if code == E_NOTFOUND {
            SoundError::NoDevice
        } else if code == AUDCLNT_E_DEVICE_INVALIDATED || code == AUDCLNT_E_SERVICE_NOT_RUNNING || code == AUDCLNT_E_RESOURCES_INVALIDATED {
            SoundError::Lost
        } else {
            SoundError::Os { context, code: code.0 }
        }
    }
}

/// COM on this thread, for as long as it lives.
struct Com {
    initialized: bool,
}

impl Com {
    fn init() -> Self {
        // SAFETY: No reserved pointer; balanced in `drop` when it succeeded (S_OK or S_FALSE). A
        // thread already in another apartment (RPC_E_CHANGED_MODE) keeps it and is not balanced.
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self { initialized: result.is_ok() }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Balances the successful `CoInitializeEx` of `init`, on the same thread (the
            // owner is not `Send`), after every COM object made here was released.
            unsafe { CoUninitialize() };
        }
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: The handle came from `CreateEventW` and is closed only here.
        drop(unsafe { CloseHandle(self.0) });
    }
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice, SoundError> {
    // SAFETY: Plain COM call on a live enumerator.
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(error("finding the default output device"))
}

fn device_id(device: &IMMDevice) -> Result<String, SoundError> {
    // SAFETY: Plain COM call on a live device.
    let id = unsafe { device.GetId() }.map_err(error("reading the output device's ID"))?;
    // SAFETY: `GetId` returned a valid null-terminated string that the caller owns.
    let text = unsafe { id.to_string() }.unwrap_or_default();
    // SAFETY: Frees the string `GetId` allocated with the COM allocator, once.
    unsafe { CoTaskMemFree(Some(id.0 as *const c_void)) };
    Ok(text)
}

/// The capture's format from the mix format `GetMixFormat` returned.
///
/// # Safety
///
/// `format` must point to a valid WAVEFORMATEX, followed by the rest of a WAVEFORMATEXTENSIBLE
/// when its tag says so and `cbSize` covers it.
unsafe fn parse_mix_format(format: *const WAVEFORMATEX) -> Option<LoopbackFormat> {
    // SAFETY: Valid per the contract; the structure is packed, so it is read unaligned.
    let base = unsafe { format.read_unaligned() };
    let extensible_size = (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16;
    let (float_subformat, mask) = if u32::from(base.wFormatTag) == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= extensible_size {
        // SAFETY: The tag and `cbSize` say the extensible part follows (the contract).
        let ext = unsafe { format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
        let sub = ext.SubFormat;
        let float = if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            Some(true)
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            Some(false)
        } else {
            None
        };
        (float, ext.dwChannelMask)
    } else {
        (None, 0)
    };
    LoopbackFormat::from_wave(base.wFormatTag, base.nChannels, base.nSamplesPerSec, base.wBitsPerSample, float_subformat, mask)
}

/// The performance counter now, in 100-ns units, as `GetBuffer` gives capture times.
fn qpc_100ns(frequency: i64) -> Option<u64> {
    let mut counter = 0i64;
    // SAFETY: The pointer is valid for the write.
    unsafe { QueryPerformanceCounter(&mut counter) }.ok()?;
    let (counter, frequency) = (u128::try_from(counter).ok()?, u128::try_from(frequency).ok()?);
    u64::try_from(counter * 10_000_000 / frequency.max(1)).ok()
}

pub struct Loopback {
    // Fields drop in this order: the stream's objects, then the event, then COM.
    capture: IAudioCaptureClient,
    client: IAudioClient,
    enumerator: IMMDeviceEnumerator,
    event: Event,
    device_id: String,
    format: LoopbackFormat,
    qpc_frequency: i64,
    next_device_check: Instant,
    _com: Com,
}

impl Loopback {
    pub fn open() -> Result<Self, SoundError> {
        let com = Com::init();
        // SAFETY: COM is initialized on this thread; the class and context are valid.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(error("creating the device enumerator"))?;
        let device = default_device(&enumerator)?;
        let device_id = device_id(&device)?;
        // SAFETY: Plain COM call on a live device; no activation parameters.
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(error("activating the audio client"))?;
        // SAFETY: Plain COM call; the returned format is freed below.
        let mix = unsafe { client.GetMixFormat() }.map_err(error("reading the mix format"))?;
        // SAFETY: `GetMixFormat` returned a valid (possibly extensible) format.
        let format = unsafe { parse_mix_format(mix) };
        let initialized = format.map(|_| {
            // SAFETY: Shared mode with loopback and events, buffer and period 0 as event-driven
            // shared streams require; `mix` is the engine's own format, valid until freed below.
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    mix,
                    None,
                )
            }
        });
        // SAFETY: Frees the format `GetMixFormat` allocated with the COM allocator, once.
        unsafe { CoTaskMemFree(Some(mix as *const c_void)) };
        let format = format.ok_or(SoundError::UnsupportedFormat)?;
        initialized.unwrap_or(Ok(())).map_err(error("starting the loopback stream"))?;
        // SAFETY: Unnamed auto-reset event, not signalled; closed by `Event`'s drop.
        let event = Event(unsafe { CreateEventW(None, false, false, None) }.map_err(error("creating the capture event"))?);
        // SAFETY: The client is initialized for events; the handle outlives the stream (field order).
        unsafe { client.SetEventHandle(event.0) }.map_err(error("setting the capture event"))?;
        // SAFETY: Plain COM call on an initialized loopback client.
        let capture: IAudioCaptureClient = unsafe { client.GetService() }.map_err(error("opening the capture buffer"))?;
        let mut qpc_frequency = 0i64;
        // SAFETY: The pointer is valid for the write.
        unsafe { QueryPerformanceFrequency(&mut qpc_frequency) }.map_err(error("reading the counter frequency"))?;
        // SAFETY: Plain COM call on an initialized client.
        unsafe { client.Start() }.map_err(error("starting the capture"))?;
        Ok(Self {
            capture,
            client,
            enumerator,
            event,
            device_id,
            format,
            qpc_frequency,
            next_device_check: Instant::now() + DEVICE_CHECK,
            _com: com,
        })
    }

    pub fn format(&self) -> LoopbackFormat {
        self.format
    }

    pub fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        let now = Instant::now();
        if now >= self.next_device_check {
            self.next_device_check = now + DEVICE_CHECK;
            let current = default_device(&self.enumerator).and_then(|d| device_id(&d));
            if current.as_deref().ok() != Some(self.device_id.as_str()) {
                return Ok(LoopbackEvent::DeviceChanged);
            }
        }
        if let Some(packet) = self.read_packet()? {
            return Ok(LoopbackEvent::Audio(packet));
        }
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: The event handle is open for the life of `self`.
        unsafe { WaitForSingleObject(self.event.0, millis) };
        Ok(match self.read_packet()? {
            Some(packet) => LoopbackEvent::Audio(packet),
            None => LoopbackEvent::Nothing,
        })
    }

    fn read_packet(&mut self) -> Result<Option<Packet>, SoundError> {
        // SAFETY: Plain COM call on the started stream.
        let pending = unsafe { self.capture.GetNextPacketSize() }.map_err(error("reading the packet size"))?;
        if pending == 0 {
            return Ok(None);
        }
        let mut data: *mut u8 = std::ptr::null_mut();
        let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
        // SAFETY: Every pointer is valid for its write; the packet is released below on this
        // thread before the next `GetBuffer`.
        unsafe { self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) }
            .map_err(error("reading a packet"))?;
        if frames == 0 {
            return Ok(None);
        }
        let flag = |f: windows::Win32::Media::Audio::_AUDCLNT_BUFFERFLAGS| flags & f.0.cast_unsigned() != 0;
        let silent = flag(AUDCLNT_BUFFERFLAGS_SILENT);
        let len = frames as usize * self.format.frame_bytes();
        let bytes = if silent || data.is_null() {
            vec![0; len]
        } else {
            // SAFETY: `GetBuffer` gave `frames` whole frames at `data`, valid until the release.
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
        };
        // SAFETY: Releases the whole packet just read, as the API requires.
        unsafe { self.capture.ReleaseBuffer(frames) }.map_err(error("releasing a packet"))?;
        let age = if flag(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR) || qpc == 0 {
            None
        } else {
            qpc_100ns(self.qpc_frequency).and_then(|now| now.checked_sub(qpc)).map(|d| Duration::from_nanos(d.saturating_mul(100)))
        };
        Ok(Some(Packet { data: bytes, silent, discontinuity: flag(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY), age }))
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: Plain COM call; stopping a stream that already failed only returns an error.
        drop(unsafe { self.client.Stop() });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sound::SampleType;

    fn open_or_skip() -> Option<Loopback> {
        match Loopback::open() {
            Err(SoundError::NoDevice) => {
                eprintln!("skipped: this machine has no sound output device");
                None
            }
            other => Some(other.unwrap()),
        }
    }

    /// Captures whatever plays (nothing is played by the test) and checks the format and that the
    /// capture starts, reads and stops cleanly, twice in a row.
    #[test]
    fn the_default_devices_loopback_starts_reads_and_stops() {
        for _ in 0..2 {
            let Some(mut capture) = open_or_skip() else { return };
            let format = capture.format();
            assert!(format.channels >= 1 && (8_000..=384_000).contains(&format.sample_rate), "{format:?}");
            let end = Instant::now() + Duration::from_millis(300);
            while Instant::now() < end {
                match capture.next(Duration::from_millis(20)).unwrap() {
                    LoopbackEvent::Audio(packet) => {
                        assert!(!packet.data.is_empty());
                        assert_eq!(packet.data.len() % format.frame_bytes(), 0, "whole frames");
                        if let Some(age) = packet.age {
                            assert!(age < Duration::from_secs(1), "age {age:?}");
                        }
                    }
                    LoopbackEvent::Nothing | LoopbackEvent::DeviceChanged => {}
                }
            }
            drop(capture);
        }
    }

    #[test]
    fn the_mix_formats_are_read_from_the_os_structures() {
        let mut ext = WAVEFORMATEXTENSIBLE::default();
        ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
        ext.Format.nChannels = 2;
        ext.Format.nSamplesPerSec = 48_000;
        ext.Format.wBitsPerSample = 32;
        ext.Format.cbSize = 22;
        ext.dwChannelMask = 0x3;
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        // SAFETY: A complete WAVEFORMATEXTENSIBLE.
        let f = unsafe { parse_mix_format((&raw const ext).cast()) }.unwrap();
        assert_eq!((f.sample, f.channels, f.sample_rate, f.channel_mask), (SampleType::F32, 2, 48_000, 0x3));
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_PCM;
        ext.Format.wBitsPerSample = 16;
        // SAFETY: As above.
        assert_eq!(unsafe { parse_mix_format((&raw const ext).cast()) }.unwrap().sample, SampleType::I16);
        ext.Format.cbSize = 0;
        // SAFETY: As above; `cbSize` now says only the base structure counts.
        assert_eq!(unsafe { parse_mix_format((&raw const ext).cast()) }, None, "extensible without its part");
    }

    /// Plays digital silence on the default device (nothing audible) and measures how old each
    /// loopback packet is when it is read: the capture's share of the server's delay. Run by hand:
    /// `cargo test -p rmstsc-platform --release loopback_delay -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement; opens a render stream on the default device"]
    fn loopback_delay_with_silence_playing() {
        use windows::Win32::Media::Audio::IAudioRenderClient;
        let Some(mut capture) = open_or_skip() else { return };
        // SAFETY: COM is initialized on this thread by the capture; plain COM calls below.
        let render = unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
            let mix = client.GetMixFormat().unwrap();
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix, None).unwrap();
            CoTaskMemFree(Some(mix as *const c_void));
            client
        };
        // SAFETY: Plain COM calls on the initialized render client; every buffer is released
        // with the silent flag, so its memory is never written or played.
        unsafe {
            let out: IAudioRenderClient = render.GetService().unwrap();
            let size = render.GetBufferSize().unwrap();
            out.GetBuffer(size).unwrap();
            out.ReleaseBuffer(size, AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned()).unwrap();
            render.Start().unwrap();
            let mut ages = Vec::new();
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                let free = size - render.GetCurrentPadding().unwrap();
                if free > 0 {
                    out.GetBuffer(free).unwrap();
                    out.ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0.cast_unsigned()).unwrap();
                }
                if let LoopbackEvent::Audio(packet) = capture.next(Duration::from_millis(5)).unwrap()
                    && let Some(age) = packet.age
                {
                    ages.push((age, packet.data.len() / capture.format().frame_bytes()));
                }
            }
            render.Stop().unwrap();
            ages.sort();
            assert!(!ages.is_empty(), "no loopback packet while silence played");
            let ms = |d: Duration| d.as_secs_f64() * 1000.0;
            eprintln!(
                "{} packets of {:?} frames ({:?}): age min {:.2} ms, median {:.2} ms, 95th {:.2} ms, max {:.2} ms",
                ages.len(),
                ages.iter().map(|a| a.1).min().unwrap_or(0)..=ages.iter().map(|a| a.1).max().unwrap_or(0),
                capture.format(),
                ms(ages[0].0),
                ms(ages[ages.len() / 2].0),
                ms(ages[ages.len() * 95 / 100].0),
                ms(ages[ages.len() - 1].0),
            );
        }
    }
}
