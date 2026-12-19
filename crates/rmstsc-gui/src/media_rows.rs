//! The connection-info panel's rows about the picture and the transport: the codec being received,
//! where H.264 is decoded, where the desktop is composed, the graphics adapter, decode time and
//! frame size, and the transport. Pure: each row's text from the session's recent frames
//! (`rmstsc_session::media`), the UDP side channel's state and the window's display path, so every
//! text is unit-tested.
//!
//! "Recent" is the session's last `RECENT` graphics frames (or decoded pictures), not a time span,
//! so an idle desktop still shows what the server sent last. A row reads "—" when what it describes
//! does not exist (no session, no H.264 among the recent frames).

use std::time::Duration;

use rmstsc_session::{ChosenTransport, QuicStats, UdpState};
use rmstsc_session::media::{Codec, CodecSet, FrameRecord, MediaSnapshot};

use crate::path::CpuDecode;
use crate::stats::format_bytes;

/// What composes the session's picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Composer {
    /// No session.
    None,
    /// A graphics sink on the GPU; `composing` once the window shows its output instead of the
    /// framebuffer (the graphics pipeline is open and has drawn).
    Sink { composing: bool },
    /// IronRDP's compositor into the framebuffer, uploaded by the window. It reports no frames, so
    /// only the decoder's pictures are known.
    Framebuffer,
}

const NONE: &str = "—";

fn name(codec: Codec) -> &'static str {
    match codec {
        Codec::Avc420 => "AVC420",
        Codec::Avc444 => "AVC444",
        Codec::Avc444v2 => "AVC444v2",
        Codec::Progressive => "RemoteFX Progressive",
        Codec::ClearCodec => "ClearCodec",
        Codec::RemoteFx => "RemoteFX",
        Codec::Planar => "Planar",
        Codec::Uncompressed => "Uncompressed",
        Codec::Alpha => "Alpha",
    }
}

/// "H.264 (AVC420)", "H.264 (AVC444v2) + ClearCodec", "RemoteFX Progressive + ClearCodec".
fn codecs_label(codecs: CodecSet) -> String {
    if codecs.is_empty() {
        return "Graphics pipeline, no image codec".to_owned();
    }
    let h264: Vec<&str> = codecs.iter().filter(|c| c.is_h264()).map(name).collect();
    let others = codecs.iter().filter(|c| !c.is_h264()).map(name);
    let h264 = (!h264.is_empty()).then(|| format!("H.264 ({})", h264.join(", ")));
    h264.into_iter().chain(others.map(str::to_owned)).collect::<Vec<_>>().join(" + ")
}

fn h264_frames(snapshot: &MediaSnapshot) -> impl Iterator<Item = &FrameRecord> {
    snapshot.frames.iter().filter(|f| f.has_h264())
}

/// Codec: what the recent frames used.
pub fn codec_row(snapshot: &MediaSnapshot, composer: Composer) -> String {
    match composer {
        Composer::None => NONE.to_owned(),
        Composer::Sink { composing } => {
            if snapshot.frames.is_empty() {
                // Bitmap updates outside the graphics pipeline: a server without it, or the time
                // before it opens.
                if composing { NONE.to_owned() } else { "Bitmaps (no graphics pipeline)".to_owned() }
            } else {
                codecs_label(snapshot.frames.iter().fold(CodecSet::default(), |all, f| all.union(f.codecs)))
            }
        }
        Composer::Framebuffer if snapshot.pictures.is_empty() => "No H.264 so far".to_owned(),
        Composer::Framebuffer => "H.264 (the variant shows with GPU composition)".to_owned(),
    }
}

/// Decode: where the recent H.264 pictures were decoded. `cpu_decode` is the display path's reason
/// for decoding on the CPU, if it decodes there.
pub fn decode_row(snapshot: &MediaSnapshot, composer: Composer, cpu_decode: Option<&CpuDecode>) -> String {
    let by_path = || match cpu_decode {
        None => "GPU".to_owned(),
        Some(why) => format!("CPU ({})", why.describe()),
    };
    match composer {
        Composer::None => NONE.to_owned(),
        Composer::Framebuffer if snapshot.pictures.is_empty() => NONE.to_owned(),
        Composer::Framebuffer => by_path(),
        Composer::Sink { .. } => {
            if h264_frames(snapshot).next().is_none() {
                return NONE.to_owned();
            }
            let (gpu, planes) = h264_frames(snapshot).fold((0u64, 0u64), |(g, p), f| (g + u64::from(f.gpu_pictures), p + u64::from(f.plane_pictures)));
            match (gpu, planes, cpu_decode) {
                (0, 0, _) => by_path(),
                (_, 0, _) => "GPU".to_owned(),
                (0, _, Some(_)) => by_path(),
                // GPU decode was asked for, yet the pictures came as planes: decoded on the CPU, or
                // on the GPU and copied back (Media Foundation does not say which).
                (0, _, None) => "CPU, or GPU copied to memory (pictures arrived in memory)".to_owned(),
                (_, _, _) => "GPU (some pictures arrived in memory)".to_owned(),
            }
        }
    }
}

/// Composition: where the desktop picture is put together. `cpu_compose` is the display path's
/// reason for composing on the CPU.
pub fn composition_row(composer: Composer, cpu_compose: Option<&str>) -> String {
    match composer {
        Composer::None => NONE.to_owned(),
        Composer::Sink { composing: true } => "GPU".to_owned(),
        Composer::Sink { composing: false } => "CPU (bitmaps outside the graphics pipeline)".to_owned(),
        Composer::Framebuffer => format!("CPU ({})", cpu_compose.unwrap_or("no graphics device for GPU composition")),
    }
}

/// Graphics adapter: "Qualcomm(R) Adreno(TM) X2-90 GPU, DirectX 12".
pub fn adapter_row(adapter: Option<(wgpu::Backend, &str, bool)>) -> String {
    let Some((backend, name, software)) = adapter else { return NONE.to_owned() };
    let backend = match backend {
        wgpu::Backend::Dx12 => "DirectX 12".to_owned(),
        wgpu::Backend::Vulkan => "Vulkan".to_owned(),
        wgpu::Backend::Metal => "Metal".to_owned(),
        wgpu::Backend::Gl => "OpenGL".to_owned(),
        other => format!("{other:?}"),
    };
    let name = name.trim();
    let software = if software { ", software" } else { "" };
    if name.is_empty() { format!("{backend}{software}") } else { format!("{name}, {backend}{software}") }
}

/// "0.4 ms", "12 ms", "< 0.1 ms".
pub fn format_millis(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    if ms < 0.05 {
        "< 0.1 ms".to_owned()
    } else if ms < 9.95 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

/// The average decode time and H.264 size of the recent H.264 frames; with the framebuffer, of the
/// recent pictures (marked "per picture"). `None` without H.264.
fn averages(snapshot: &MediaSnapshot, composer: Composer) -> Option<(Duration, u64, &'static str)> {
    let (count, decode, bytes, unit) = match composer {
        Composer::None => return None,
        Composer::Sink { .. } => {
            let (n, d, b) = h264_frames(snapshot).fold((0u32, Duration::ZERO, 0u64), |(n, d, b), f| (n + 1, d + f.decode, b + f.h264_bytes));
            (n, d, b, "")
        }
        Composer::Framebuffer => {
            let (n, d, b) = snapshot.pictures.iter().fold((0u32, Duration::ZERO, 0u64), |(n, d, b), p| (n + 1, d + p.decode, b + p.bytes));
            (n, d, b, " per picture")
        }
    };
    (count > 0).then(|| (decode / count, bytes / u64::from(count), unit))
}

/// Decode time: the recent average per H.264 frame.
pub fn decode_time_row(snapshot: &MediaSnapshot, composer: Composer) -> String {
    averages(snapshot, composer).map_or(NONE.to_owned(), |(decode, _, unit)| format!("{}{unit}", format_millis(decode)))
}

/// Frame size: the recent average H.264 bytes per frame.
pub fn frame_size_row(snapshot: &MediaSnapshot, composer: Composer) -> String {
    averages(snapshot, composer).map_or(NONE.to_owned(), |(_, bytes, unit)| format!("{}{unit}", format_bytes(bytes)))
}

/// Transport: TCP, and what the UDP side channel does as IronRDP reports it. The traffic rows
/// count both transports, naming UDP's share once it carries part of the session; the round trip
/// has a row per transport.
pub fn transport_row(udp: UdpState) -> String {
    match udp {
        UdpState::Unknown | UdpState::NotAsked | UdpState::NotOffered => "TCP".to_owned(),
        UdpState::SettingUp => "TCP (UDP being set up)".to_owned(),
        UdpState::Established => "TCP (UDP up, not used yet)".to_owned(),
        UdpState::InUse => "TCP + UDP".to_owned(),
        UdpState::Failed(reason) => format!("TCP (UDP failed: {reason})"),
        UdpState::Closed => "TCP (UDP closed)".to_owned(),
    }
}

/// Transport with the own transport on (`--own-transport`): `QUIC`, `QUIC (paused 12 s)` while
/// the connection is paused, and on TCP today's texts, saying the QUIC handshake went unanswered.
/// `None` (before the first connection, or without the own transport) is today's row.
pub fn own_transport_row(chosen: Option<ChosenTransport>, paused_for: Option<Duration>, udp: UdpState) -> String {
    match (chosen, paused_for) {
        (None, _) => transport_row(udp),
        (Some(ChosenTransport::Quic), None) => "QUIC".to_owned(),
        (Some(ChosenTransport::Quic), Some(paused)) => format!("QUIC (paused {} s)", paused.as_secs()),
        (Some(ChosenTransport::TcpQuicNotAnswered), _) => {
            let tcp = transport_row(udp);
            match tcp.strip_suffix(')') {
                Some(open) => format!("{open}; QUIC not answered)"),
                None => format!("{tcp} (QUIC not answered)"),
            }
        }
    }
}

/// Round trip inside QUIC: quinn's smoothed estimate, the lowest it measured beside it.
pub fn quic_round_trip_row(stats: Option<&QuicStats>) -> String {
    let Some(stats) = stats else { return NONE.to_owned() };
    let smoothed = format_millis(stats.round_trip);
    if stats.min_round_trip.is_zero() { smoothed } else { format!("{smoothed} (lowest {})", format_millis(stats.min_round_trip)) }
}

/// Packets lost on the QUIC path, of those sent.
pub fn lost_packets_row(stats: Option<&QuicStats>) -> String {
    let Some(stats) = stats else { return NONE.to_owned() };
    let (lost, sent) = (stats.lost_packets, stats.sent_packets);
    if lost == 0 {
        return format!("None of {sent} sent");
    }
    let percent = lost as f64 * 100.0 / sent.max(1) as f64;
    let share = if percent < 0.05 { "< 0.1 %".to_owned() } else { format!("{percent:.1} %") };
    format!("{lost} of {sent} sent ({share})")
}

/// The largest UDP payload the QUIC path carries now.
pub fn path_packet_size_row(stats: Option<&QuicStats>) -> String {
    stats.map_or(NONE.to_owned(), |s| format!("{} bytes", s.path_mtu))
}

/// Pauses of a connection inside QUIC, beside the reconnects: none were reconnected.
pub fn pauses_row(count: u32, last: Option<Duration>) -> String {
    match (count, last) {
        (0, _) => "None".to_owned(),
        (n, Some(last)) => format!("{n} (last {:.1} s)", last.as_secs_f32()),
        (n, None) => format!("{n} (one going on)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmstsc_session::media::PictureRecord;

    fn frame(codecs: &[Codec], gpu: u32, planes: u32, bytes: u64, decode_us: u64) -> FrameRecord {
        FrameRecord {
            codecs: codecs.iter().copied().collect(),
            gpu_pictures: gpu,
            plane_pictures: planes,
            decoded: gpu + planes,
            h264_bytes: bytes,
            decode: Duration::from_micros(decode_us),
        }
    }

    fn frames(frames: Vec<FrameRecord>) -> MediaSnapshot {
        MediaSnapshot { frames, pictures: Vec::new() }
    }

    const COMPOSING: Composer = Composer::Sink { composing: true };

    #[test]
    fn the_codec_is_what_the_recent_frames_used() {
        assert_eq!(codec_row(&frames(vec![frame(&[Codec::Avc420], 1, 0, 100, 1)]), COMPOSING), "H.264 (AVC420)");
        assert_eq!(codec_row(&frames(vec![frame(&[Codec::Avc444], 2, 0, 100, 1)]), COMPOSING), "H.264 (AVC444)");
        assert_eq!(
            codec_row(&frames(vec![frame(&[Codec::Avc444v2], 2, 0, 100, 1), frame(&[Codec::ClearCodec, Codec::Alpha], 0, 0, 0, 0)]), COMPOSING),
            "H.264 (AVC444v2) + ClearCodec + Alpha"
        );
        // A server switching from AVC420 to AVC444v2: both while both are among the recent frames.
        assert_eq!(
            codec_row(&frames(vec![frame(&[Codec::Avc420], 1, 0, 1, 1), frame(&[Codec::Avc444v2], 2, 0, 1, 1)]), COMPOSING),
            "H.264 (AVC420, AVC444v2)"
        );
        assert_eq!(
            codec_row(&frames(vec![frame(&[Codec::Progressive], 0, 0, 0, 0), frame(&[Codec::ClearCodec], 0, 0, 0, 0)]), COMPOSING),
            "RemoteFX Progressive + ClearCodec"
        );
        assert_eq!(codec_row(&frames(vec![frame(&[], 0, 0, 0, 0)]), COMPOSING), "Graphics pipeline, no image codec");
    }

    #[test]
    fn without_graphics_frames_the_codec_says_what_is_known() {
        let empty = MediaSnapshot::default();
        assert_eq!(codec_row(&empty, Composer::None), "—");
        assert_eq!(codec_row(&empty, Composer::Sink { composing: false }), "Bitmaps (no graphics pipeline)");
        assert_eq!(codec_row(&empty, COMPOSING), "—");
        assert_eq!(codec_row(&empty, Composer::Framebuffer), "No H.264 so far");
        let decoded = MediaSnapshot { frames: vec![], pictures: vec![PictureRecord { bytes: 10, decode: Duration::ZERO }] };
        assert_eq!(codec_row(&decoded, Composer::Framebuffer), "H.264 (the variant shows with GPU composition)");
    }

    #[test]
    fn decode_follows_where_the_pictures_arrived() {
        let gpu = frames(vec![frame(&[Codec::Avc444v2], 2, 0, 1, 1), frame(&[Codec::ClearCodec], 0, 0, 0, 0)]);
        assert_eq!(decode_row(&gpu, COMPOSING, None), "GPU");
        let mixed = frames(vec![frame(&[Codec::Avc444v2], 1, 1, 1, 1)]);
        assert_eq!(decode_row(&mixed, COMPOSING, None), "GPU (some pictures arrived in memory)");
        let planes = frames(vec![frame(&[Codec::Avc420], 0, 1, 1, 1)]);
        assert_eq!(decode_row(&planes, COMPOSING, None), "CPU, or GPU copied to memory (pictures arrived in memory)");
        assert_eq!(decode_row(&planes, COMPOSING, Some(&CpuDecode::NoGpuDecode)), "CPU (--no-gpu-decode)");
        assert_eq!(
            decode_row(&planes, COMPOSING, Some(&CpuDecode::FailedInSession("cannot open".to_owned()))),
            "CPU (the GPU decoder's pictures failed during the session: cannot open)"
        );
    }

    #[test]
    fn decode_reads_a_dash_without_h264() {
        let no_h264 = frames(vec![frame(&[Codec::Progressive], 0, 0, 0, 0)]);
        assert_eq!(decode_row(&no_h264, COMPOSING, None), "—");
        assert_eq!(decode_row(&MediaSnapshot::default(), COMPOSING, None), "—");
        assert_eq!(decode_row(&MediaSnapshot::default(), Composer::None, None), "—");
        assert_eq!(decode_row(&MediaSnapshot::default(), Composer::Framebuffer, Some(&CpuDecode::NoGpuCompose)), "—");
        let decoded = MediaSnapshot { frames: vec![], pictures: vec![PictureRecord { bytes: 10, decode: Duration::ZERO }] };
        assert_eq!(decode_row(&decoded, Composer::Framebuffer, Some(&CpuDecode::NoGpuCompose)), "CPU (--no-gpu-compose)");
    }

    #[test]
    fn composition_says_where_and_why() {
        assert_eq!(composition_row(Composer::None, None), "—");
        assert_eq!(composition_row(COMPOSING, None), "GPU");
        assert_eq!(composition_row(Composer::Sink { composing: false }, None), "CPU (bitmaps outside the graphics pipeline)");
        assert_eq!(composition_row(Composer::Framebuffer, Some("--no-gpu-compose")), "CPU (--no-gpu-compose)");
        assert_eq!(composition_row(Composer::Framebuffer, None), "CPU (no graphics device for GPU composition)");
    }

    #[test]
    fn the_adapter_is_named_with_its_backend() {
        assert_eq!(adapter_row(Some((wgpu::Backend::Dx12, "Qualcomm(R) Adreno(TM) X2-90 GPU", false))), "Qualcomm(R) Adreno(TM) X2-90 GPU, DirectX 12");
        assert_eq!(adapter_row(Some((wgpu::Backend::Vulkan, "llvmpipe (LLVM 19.1.1, 256 bits)", true))), "llvmpipe (LLVM 19.1.1, 256 bits), Vulkan, software");
        assert_eq!(adapter_row(Some((wgpu::Backend::Gl, " ", false))), "OpenGL");
        assert_eq!(adapter_row(Some((wgpu::Backend::Metal, "Apple M3", false))), "Apple M3, Metal");
        assert_eq!(adapter_row(None), "—");
    }

    #[test]
    fn decode_time_and_frame_size_average_the_recent_h264_frames() {
        let snapshot = frames(vec![
            frame(&[Codec::Avc444v2], 2, 0, 70_000, 300),
            // Not H.264: not counted.
            frame(&[Codec::ClearCodec], 0, 0, 0, 0),
            frame(&[Codec::Avc444v2], 2, 0, 72_000, 500),
        ]);
        assert_eq!(decode_time_row(&snapshot, COMPOSING), "0.4 ms");
        assert_eq!(frame_size_row(&snapshot, COMPOSING), "71 kB");
        let no_h264 = frames(vec![frame(&[Codec::ClearCodec], 0, 0, 0, 0)]);
        assert_eq!((decode_time_row(&no_h264, COMPOSING), frame_size_row(&no_h264, COMPOSING)), ("—".to_owned(), "—".to_owned()));
        assert_eq!(decode_time_row(&snapshot, Composer::None), "—");
    }

    #[test]
    fn with_the_framebuffer_the_averages_are_per_picture() {
        let pictures = vec![PictureRecord { bytes: 3_000, decode: Duration::from_millis(6) }, PictureRecord { bytes: 1_000, decode: Duration::from_millis(8) }];
        let snapshot = MediaSnapshot { frames: vec![], pictures };
        assert_eq!(decode_time_row(&snapshot, Composer::Framebuffer), "7.0 ms per picture");
        assert_eq!(frame_size_row(&snapshot, Composer::Framebuffer), "2 kB per picture");
        assert_eq!(decode_time_row(&MediaSnapshot::default(), Composer::Framebuffer), "—");
    }

    #[test]
    fn milliseconds_read_naturally() {
        assert_eq!(format_millis(Duration::ZERO), "< 0.1 ms");
        assert_eq!(format_millis(Duration::from_micros(40)), "< 0.1 ms");
        assert_eq!(format_millis(Duration::from_micros(400)), "0.4 ms");
        assert_eq!(format_millis(Duration::from_micros(6_340)), "6.3 ms");
        assert_eq!(format_millis(Duration::from_micros(9_960)), "10 ms");
        assert_eq!(format_millis(Duration::from_micros(12_400)), "12 ms");
    }

    fn quic(round_trip_us: u64, lowest_us: u64, lost: u64, sent: u64, mtu: u16) -> QuicStats {
        QuicStats {
            connection: 1,
            round_trip: Duration::from_micros(round_trip_us),
            min_round_trip: Duration::from_micros(lowest_us),
            bytes_in: 0,
            bytes_out: 0,
            lost_packets: lost,
            sent_packets: sent,
            path_mtu: mtu,
        }
    }

    #[test]
    fn the_own_transport_says_quic_paused_or_tcp_after_no_answer() {
        assert_eq!(own_transport_row(Some(ChosenTransport::Quic), None, UdpState::NotAsked), "QUIC");
        assert_eq!(own_transport_row(Some(ChosenTransport::Quic), Some(Duration::from_millis(12_400)), UdpState::NotAsked), "QUIC (paused 12 s)");
        assert_eq!(own_transport_row(Some(ChosenTransport::Quic), Some(Duration::from_millis(300)), UdpState::Unknown), "QUIC (paused 0 s)");
        assert_eq!(own_transport_row(Some(ChosenTransport::TcpQuicNotAnswered), None, UdpState::NotAsked), "TCP (QUIC not answered)");
        // On TCP the UDP side channel still says what it does.
        assert_eq!(own_transport_row(Some(ChosenTransport::TcpQuicNotAnswered), None, UdpState::InUse), "TCP + UDP (QUIC not answered)");
        assert_eq!(
            own_transport_row(Some(ChosenTransport::TcpQuicNotAnswered), None, UdpState::SettingUp),
            "TCP (UDP being set up; QUIC not answered)"
        );
        // Before the first connection, or without the own transport: today's texts.
        assert_eq!(own_transport_row(None, None, UdpState::NotAsked), "TCP");
        assert_eq!(own_transport_row(None, None, UdpState::InUse), "TCP + UDP");
    }

    #[test]
    fn the_quic_figures_read_naturally() {
        assert_eq!(quic_round_trip_row(Some(&quic(5_200, 2_100, 0, 0, 1200))), "5.2 ms (lowest 2.1 ms)");
        assert_eq!(quic_round_trip_row(Some(&quic(5_200, 0, 0, 0, 1200))), "5.2 ms");
        assert_eq!(quic_round_trip_row(None), "—");
        assert_eq!(lost_packets_row(Some(&quic(1, 1, 0, 2_400, 1200))), "None of 2400 sent");
        assert_eq!(lost_packets_row(Some(&quic(1, 1, 3, 2_400, 1200))), "3 of 2400 sent (0.1 %)");
        assert_eq!(lost_packets_row(Some(&quic(1, 1, 1, 20_000, 1200))), "1 of 20000 sent (< 0.1 %)");
        assert_eq!(lost_packets_row(Some(&quic(1, 1, 30, 200, 1200))), "30 of 200 sent (15.0 %)");
        assert_eq!(lost_packets_row(None), "—");
        assert_eq!(path_packet_size_row(Some(&quic(1, 1, 0, 0, 1452))), "1452 bytes");
        assert_eq!(path_packet_size_row(None), "—");
    }

    #[test]
    fn pauses_are_counted_with_the_last_one() {
        assert_eq!(pauses_row(0, None), "None");
        assert_eq!(pauses_row(1, Some(Duration::from_millis(12_400))), "1 (last 12.4 s)");
        assert_eq!(pauses_row(2, None), "2 (one going on)");
    }

    #[test]
    fn the_transport_says_what_the_udp_side_channel_does() {
        for tcp_only in [UdpState::Unknown, UdpState::NotAsked, UdpState::NotOffered] {
            assert_eq!(transport_row(tcp_only), "TCP", "{tcp_only:?}");
        }
        assert_eq!(transport_row(UdpState::SettingUp), "TCP (UDP being set up)");
        assert_eq!(transport_row(UdpState::Established), "TCP (UDP up, not used yet)");
        // The traffic rows count both transports.
        assert_eq!(transport_row(UdpState::InUse), "TCP + UDP");
        assert_eq!(transport_row(UdpState::Failed("handshake-timeout")), "TCP (UDP failed: handshake-timeout)");
        assert_eq!(transport_row(UdpState::Closed), "TCP (UDP closed)");
    }
}
