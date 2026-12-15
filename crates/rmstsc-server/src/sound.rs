//! The sound channel (MS-RDPEA) on the server side (plan 5 task 5): what this machine plays goes
//! to the client as 16-bit PCM over the `RDPSND` static channel.
//!
//! IronRDP's `RdpsndServer` negotiates with the client and builds the wave PDUs; this module adds
//! what the embedder owns:
//!
//! - [`SoundFactory`]: one handler per connection, offering PCM only (48 kHz stereo first, which is
//!   the usual Windows mix rate, so usually nothing is resampled). IronRDP also has ADPCM, G.711
//!   and GSM encoders, but each wave would then have to be a whole codec block (an ADPCM block of
//!   1024 bytes is 42 ms of stereo at 48 kHz), which costs more delay than the 1.5 Mbit/s of PCM
//!   costs on a local network.
//! - The capture thread, started by the handler's `start` (only for a client that asked for audio
//!   and agreed on a format) and stopped by its `stop` (the client closed the channel, the session
//!   ended, or another client took it over). Nothing is captured while no such client is
//!   connected. The thread opens the machine's sound through [`SoundAccess`], converts each packet
//!   (`audio::Converter`), keeps silence off the wire (`audio::SilenceGate`) and hands the waves
//!   to the connection, marked with the session's validity flag so that a wave still queued when
//!   the session ends is never sent to the next client.
//!
//! Waves are sent as the OS delivers packets (10 ms each on Windows), several packets that are
//! already waiting together. At most [`IN_FLIGHT`] waves wait for the connection; a wave that finds
//! no room is dropped rather than queued, so a slow link loses sound instead of delaying it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{RdpsndTransport, ServerEvent, ServerEventSender, SoundServerFactory};
use rmstsc_platform::sound::{LoopbackCapture, LoopbackEvent, LoopbackFormat, Packet, SoundError};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info};

use crate::audio::{Converter, SilenceGate, audible};
use crate::gfx::EventSlot;
use crate::outage::{Outage, Report, seconds};
use crate::stats::ServerStats;

/// How long to wait for a packet before looking at the stop flag again.
const PACKET_WAIT: Duration = Duration::from_millis(20);
/// How often to try again while the sound cannot be captured.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Silence still sent after the last audible packet.
pub const SILENCE_TAIL: Duration = Duration::from_millis(200);
/// Waves handed to the connection and not yet written.
pub const IN_FLIGHT: usize = 6;
/// The largest wave: whatever waits beyond it is sent in the next one.
const MAX_WAVE_BYTES: usize = 16 * 1024;

/// An open capture of what the machine plays. Used on the thread that opened it only.
pub trait SoundSource {
    fn format(&self) -> LoopbackFormat;
    /// The next packet, waiting up to `timeout`; an error ends the capture.
    fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError>;
}

impl SoundSource for LoopbackCapture {
    fn format(&self) -> LoopbackFormat {
        LoopbackCapture::format(self)
    }

    fn next(&mut self, timeout: Duration) -> Result<LoopbackEvent, SoundError> {
        LoopbackCapture::next(self, timeout)
    }
}

/// The machine's sound, as the server captures it.
pub trait SoundAccess: Send + Sync + 'static {
    /// Starts capturing what the default output device plays.
    fn open(&self) -> Result<Box<dyn SoundSource>, SoundError>;
}

/// The real sound: the platform's loopback capture.
pub(crate) struct RealSound;

impl SoundAccess for RealSound {
    fn open(&self) -> Result<Box<dyn SoundSource>, SoundError> {
        Ok(Box::new(LoopbackCapture::open()?))
    }
}

fn pcm(channels: u16, rate: u32) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: rate,
        n_avg_bytes_per_sec: rate * u32::from(channels) * 2,
        n_block_align: channels * 2,
        bits_per_sample: 16,
        data: None,
    }
}

/// What the server offers, most preferred first.
pub fn offered_formats() -> Vec<AudioFormat> {
    vec![pcm(2, 48_000), pcm(2, 44_100), pcm(2, 22_050), pcm(1, 44_100), pcm(1, 22_050)]
}

/// Builds each connection's sound handler.
pub(crate) struct SoundFactory {
    pub access: Arc<dyn SoundAccess>,
    pub events: EventSlot,
    pub stats: Arc<ServerStats>,
}

impl ServerEventSender for SoundFactory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        if let Ok(mut slot) = self.events.lock() {
            *slot = Some(sender);
        }
    }
}

impl SoundServerFactory for SoundFactory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(SoundHandler {
            formats: offered_formats(),
            access: self.access.clone(),
            events: self.events.clone(),
            stats: self.stats.clone(),
            live: None,
        })
    }

    fn transport(&self) -> RdpsndTransport {
        RdpsndTransport::Static
    }
}

struct SoundHandler {
    formats: Vec<AudioFormat>,
    access: Arc<dyn SoundAccess>,
    events: EventSlot,
    stats: Arc<ServerStats>,
    /// The running capture's validity flag; cleared to stop it.
    live: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for SoundHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundHandler").field("running", &self.live.is_some()).finish()
    }
}

impl RdpsndServerHandler for SoundHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        // `common` is in the server's order of preference.
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.stop();
        let format = format.format();
        let (rate, channels) = (format.n_samples_per_sec, format.n_channels);
        let live = Arc::new(AtomicBool::new(true));
        let pipeline = Pipeline {
            access: self.access.clone(),
            events: self.events.clone(),
            stats: self.stats.clone(),
            live: live.clone(),
            rate,
            channels,
        };
        std::thread::Builder::new()
            .name("rmstsc-sound-capture".into())
            .spawn(move || pipeline.run())
            .map_err(|e| Box::new(e) as Box<dyn RdpsndError>)?;
        info!(rate, channels, "the client takes the sound as PCM; capturing what this machine plays");
        ServerStats::bump(&self.stats.sound_streams_started);
        self.live = Some(live);
        Ok(())
    }

    fn stop(&mut self) {
        // The thread sees the flag within `PACKET_WAIT` and ends by itself; it is not waited for,
        // since this runs on the connection's own loop. Its queued waves are discarded at once.
        if let Some(live) = self.live.take() {
            live.store(false, Ordering::Relaxed);
            debug!("sound capture stopped");
        }
    }
}

impl Drop for SoundHandler {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One session's capture: from the machine's sound to the connection.
struct Pipeline {
    access: Arc<dyn SoundAccess>,
    events: EventSlot,
    stats: Arc<ServerStats>,
    live: Arc<AtomicBool>,
    rate: u32,
    channels: u16,
}

/// Captured audio not yet sent, and when its oldest frame was captured.
struct Pending {
    pcm: Vec<u8>,
    captured: Option<Instant>,
}

impl Pipeline {
    fn running(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }

    fn run(self) {
        let started = Instant::now();
        let in_flight = Arc::new(Semaphore::new(IN_FLIGHT));
        // Right after a logon the session's sound device takes a few seconds to appear: logged
        // when that starts and ends, not every second.
        let mut outage = Outage::default();
        let mut sent = (0u64, Duration::ZERO, Duration::ZERO); // waves, total delay, longest delay
        while self.running() {
            let mut source = match self.access.open() {
                Ok(source) => source,
                Err(error) => {
                    match outage.failed(Instant::now()) {
                        Some(Report::Started) => info!(%error, "the sound cannot be captured; trying again every second"),
                        Some(Report::Still(lasted)) => {
                            info!(%error, lasted_s = seconds(lasted), "the sound still cannot be captured; trying again every second");
                        }
                        None => debug!(%error, "the sound cannot be captured"),
                    }
                    self.sleep(RETRY_INTERVAL);
                    continue;
                }
            };
            if let Some(lasted) = outage.ended(Instant::now()) {
                info!(lasted_s = seconds(lasted), "the sound can be captured again");
            }
            let format = source.format();
            info!(?format, "capturing the sound");
            let mut converter = Converter::new(format, self.rate, self.channels);
            let mut gate = SilenceGate::new(SILENCE_TAIL);
            let frame_bytes = usize::from(self.channels) * 2;
            let bytes_per_second = f64::from(self.rate) * frame_bytes as f64;
            let reopen = loop {
                if !self.running() {
                    break false;
                }
                let mut pending = Pending { pcm: Vec::new(), captured: None };
                let mut first = true;
                let outcome = loop {
                    let wait = if first { PACKET_WAIT } else { Duration::ZERO };
                    first = false;
                    match source.next(wait) {
                        Ok(LoopbackEvent::Audio(packet)) => {
                            self.take(packet, &mut converter, &mut gate, bytes_per_second, &mut pending);
                            if pending.pcm.len() >= MAX_WAVE_BYTES {
                                break None;
                            }
                        }
                        Ok(LoopbackEvent::Nothing) => break None,
                        Ok(LoopbackEvent::DeviceChanged) => {
                            info!("the default sound device changed; capturing the new one");
                            break Some(None);
                        }
                        Err(error) => break Some(Some(error)),
                    }
                };
                if !pending.pcm.is_empty() {
                    self.send(pending, started, &in_flight, &mut sent);
                }
                match outcome {
                    None => {}
                    Some(None) => break true,
                    Some(Some(error)) => {
                        info!(%error, "the sound capture stopped; starting it again");
                        self.sleep(Duration::from_millis(100));
                        break true;
                    }
                }
            };
            drop(source);
            if !reopen {
                break;
            }
        }
        if sent.0 > 0 {
            let average = sent.1 / u32::try_from(sent.0).unwrap_or(u32::MAX);
            info!(
                waves = sent.0,
                average_delay_ms = format_args!("{:.1}", average.as_secs_f64() * 1000.0),
                longest_delay_ms = format_args!("{:.1}", sent.2.as_secs_f64() * 1000.0),
                "sound stream ended (delay: from capture to the connection)"
            );
        }
    }

    /// Converts `packet` and adds it to what waits to be sent, if the gate lets it through.
    fn take(&self, packet: Packet, converter: &mut Converter, gate: &mut SilenceGate, bytes_per_second: f64, pending: &mut Pending) {
        if packet.discontinuity {
            converter.reset();
        }
        let start = pending.pcm.len();
        converter.convert(&packet.data, &mut pending.pcm);
        let converted = &pending.pcm[start..];
        let duration = Duration::from_secs_f64(converted.len() as f64 / bytes_per_second.max(1.0));
        if !gate.admit(!packet.silent && audible(converted), duration) {
            pending.pcm.truncate(start);
            return;
        }
        if pending.captured.is_none() {
            pending.captured = Some(Instant::now().checked_sub(packet.age.unwrap_or_default()).unwrap_or_else(Instant::now));
        }
    }

    fn send(&self, pending: Pending, started: Instant, in_flight: &Arc<Semaphore>, sent: &mut (u64, Duration, Duration)) {
        let sender = self.events.lock().ok().and_then(|slot| slot.clone());
        let Some(sender) = sender else { return };
        let Ok(permit) = in_flight.clone().try_acquire_owned() else {
            ServerStats::bump(&self.stats.sound_waves_dropped);
            return;
        };
        let captured = pending.captured.unwrap_or_else(Instant::now);
        // Milliseconds since the stream started, at the capture of the wave's first frame.
        let timestamp = u32::try_from(captured.saturating_duration_since(started).as_millis() % (1 << 32)).unwrap_or(0);
        let bytes = pending.pcm.len();
        let live = self.live.clone();
        let event = ServerEvent::RdpsndWithValidity {
            message: RdpsndServerMessage::Wave(pending.pcm, timestamp),
            permit: Some(permit),
            is_current: Box::new(move || live.load(Ordering::Relaxed)),
        };
        if sender.send(event).is_err() {
            return;
        }
        let delay = captured.elapsed();
        *sent = (sent.0 + 1, sent.1 + delay, sent.2.max(delay));
        ServerStats::bump(&self.stats.sound_waves);
        self.stats.sound_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.stats.sound_delay_micros.fetch_add(u64::try_from(delay.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
        self.stats.sound_longest_delay_micros.fetch_max(u64::try_from(delay.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Sleeps `duration` in short steps, until the session stops.
    fn sleep(&self, duration: Duration) {
        let end = Instant::now() + duration;
        while self.running() && Instant::now() < end {
            std::thread::sleep((end - Instant::now()).min(Duration::from_millis(20)));
        }
    }
}

/// The server's sound, when it is shared: the machine's (through the platform), or a caller's.
pub(crate) fn factory(access: Arc<dyn SoundAccess>, stats: Arc<ServerStats>) -> SoundFactory {
    SoundFactory { access, events: Arc::new(Mutex::new(None)), stats }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn pcm_formats_are_well_formed_and_48_khz_stereo_comes_first() {
        let formats = offered_formats();
        assert_eq!((formats[0].n_samples_per_sec, formats[0].n_channels), (48_000, 2));
        for f in &formats {
            assert_eq!(f.format, WaveFormat::PCM);
            assert_eq!(f.bits_per_sample, 16);
            assert_eq!(f.n_block_align, f.n_channels * 2);
            assert_eq!(f.n_avg_bytes_per_sec, f.n_samples_per_sec * u32::from(f.n_block_align));
        }
    }
}
