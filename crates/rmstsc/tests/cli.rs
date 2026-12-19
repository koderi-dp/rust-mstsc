#![allow(clippy::unwrap_used)]

use std::process::Command;
use std::time::Duration;

use clap::Parser;
use rmstsc::args::{Args, target_from};
use rmstsc::metrics::Metrics;
use rmstsc_resilience::StopReason;
use rmstsc_session::{H264Decode, LinkStats, SessionEvent, UdpOffer};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn metrics_records_outage_duration() {
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connecting { attempt: 0 }, ms(0));
    m.record(&SessionEvent::Connected, ms(400));
    m.record(&SessionEvent::FrameReady, ms(500));
    m.record(&SessionEvent::Reconnecting { attempt: 1, delay: Duration::ZERO }, ms(10_000));
    m.record(&SessionEvent::Connecting { attempt: 1 }, ms(10_000));
    m.record(&SessionEvent::Connected, ms(12_500));
    m.record(&SessionEvent::Stopped(StopReason::UserClosed), ms(13_000));
    assert_eq!(m.connects, 2);
    assert_eq!(m.reconnect_attempts, 1);
    assert_eq!(m.frames, 1);
    assert_eq!(m.first_connect_ms, Some(400));
    assert_eq!(m.outages_ms, vec![2500]);
    assert_eq!(m.stop_reason.as_deref(), Some("UserClosed"));
    assert_eq!(m.server_end_reason, None, "only a server's ending has a reason");
    assert_eq!(m.server_end_message, None);
}

#[test]
fn metrics_say_why_the_server_ended_the_session() {
    use rmstsc_resilience::ServerEndReason as R;
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connected, ms(400));
    m.record(&SessionEvent::Stopped(StopReason::ServerClosed(R::LoggedOff)), ms(1_000));
    // `stop_reason` keeps its earlier value; the reason is a field of its own.
    assert_eq!(m.stop_reason.as_deref(), Some("ServerClosed"));
    assert_eq!(m.server_end_reason.as_deref(), Some("LoggedOff"));
    assert_eq!(m.server_end_message.as_deref(), Some("You were logged off from the remote computer."));
    let json = serde_json::to_value(&m).unwrap();
    assert_eq!(json["stop_reason"], "ServerClosed");
    assert_eq!(json["server_end_reason"], "LoggedOff");

    let mut m = Metrics::default();
    m.record(&SessionEvent::Stopped(StopReason::ServerClosed(R::Other(Some(0x102)))), ms(1_000));
    assert_eq!(m.server_end_reason.as_deref(), Some("Other"));
    assert_eq!(m.server_end_message.as_deref(), Some("The remote computer ended the session (code 0x00000102)."));
}

fn link(round_trip_ms: u64, bytes_in: u64, bytes_out: u64) -> LinkStats {
    LinkStats { round_trip: ms(round_trip_ms), min_round_trip: None, bytes_in, bytes_out }
}

#[test]
fn metrics_record_the_round_trip_and_traffic() {
    let mut m = Metrics::default();
    assert_eq!((m.round_trip_ms_min, m.round_trip_ms_last, m.bytes_in, m.bytes_out), (None, None, 0, 0));
    m.record_link(link(30, 1_000, 200));
    m.record_link(link(12, 5_000, 900));
    m.record_link(link(20, 8_000, 1_000));
    assert_eq!(m.round_trip_ms_min, Some(12.0));
    assert_eq!(m.round_trip_ms_last, Some(20.0));
    assert_eq!((m.bytes_in, m.bytes_out), (8_000, 1_000));
}

#[test]
fn traffic_is_summed_over_reconnects() {
    let mut m = Metrics::default();
    m.record_link(link(10, 50_000, 4_000));
    // A new connection counts from zero again.
    m.record_link(link(10, 300, 100));
    m.record_link(link(10, 1_300, 600));
    assert_eq!((m.bytes_in, m.bytes_out), (51_300, 4_600));
}

#[test]
fn a_round_trip_not_measured_yet_is_not_the_minimum() {
    let mut m = Metrics::default();
    m.record_link(link(0, 0, 0));
    assert_eq!(m.round_trip_ms_min, None);
    m.record_link(link(15, 100, 100));
    m.record_link(link(0, 0, 0)); // a fresh connection before any data
    assert_eq!(m.round_trip_ms_min, Some(15.0));
    let json = serde_json::to_string(&m).unwrap();
    assert!(json.contains("\"round_trip_ms_min\":15.0"), "{json}");
    assert!(json.contains("\"bytes_in\":100"), "{json}");
}

#[test]
fn missing_password_exits_64() {
    let out = Command::new(env!("CARGO_BIN_EXE_rmstsc"))
        .args(["localhost", "--user", "u"])
        .env_remove("RMSTSC_PASSWORD")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&out.stderr).contains("RMSTSC_PASSWORD is not set"));
}

#[test]
fn metrics_and_debug_output_do_not_contain_password() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    let target = target_from(&args, "hunter2".into());
    assert!(!format!("{target:?}").contains("hunter2"));
    assert!(!format!("{args:?}").contains("hunter2"));
    assert!(!serde_json::to_string(&Metrics::default()).unwrap().contains("hunter2"));
}

#[test]
fn password_is_not_a_command_line_option() {
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--password", "x"]).is_err());
}

#[test]
fn insecure_options_are_off_by_default_and_opt_in() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    let t = target_from(&args, "p".into());
    assert!(!t.accept_invalid_certificate);
    assert!(!t.allow_tls_only);

    let args = Args::try_parse_from([
        "rmstsc", "h", "--user", "u", "--insecure-accept-any-certificate", "--allow-tls-only",
    ])
    .unwrap();
    let t = target_from(&args, "p".into());
    assert!(t.accept_invalid_certificate);
    assert!(t.allow_tls_only);
}

#[test]
fn no_outage_is_recorded_before_the_first_connection() {
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connecting { attempt: 0 }, ms(0));
    m.record(&SessionEvent::Reconnecting { attempt: 1, delay: Duration::ZERO }, ms(1_000));
    m.record(&SessionEvent::Reconnecting { attempt: 2, delay: Duration::ZERO }, ms(3_000));
    m.record(&SessionEvent::Connected, ms(5_000));
    assert_eq!(m.reconnect_attempts, 2);
    assert_eq!(m.first_connect_ms, Some(5_000));
    assert!(m.outages_ms.is_empty(), "failed initial connects are not an outage: {:?}", m.outages_ms);
}

#[test]
fn open_outage_is_flushed_when_the_session_stops() {
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connected, ms(400));
    m.record(&SessionEvent::Reconnecting { attempt: 1, delay: Duration::ZERO }, ms(10_000));
    m.record(&SessionEvent::Stopped(StopReason::AttemptsExhausted), ms(13_000));
    assert_eq!(m.outages_ms, vec![3_000]);
    assert_eq!(m.stop_reason.as_deref(), Some("AttemptsExhausted"));
}

#[test]
fn silence_watchdog_is_off_by_default_and_opt_in() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).silence_timeout, None);
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--silence-timeout", "0"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).silence_timeout, None);
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--silence-timeout", "45"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).silence_timeout, Some(Duration::from_secs(45)));
}

#[test]
fn cert_sha256_is_off_by_default_and_parses_when_given() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).pinned_cert_sha256, None);
    let hex = "AB:CD:".repeat(15) + "AB:CD";
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--cert-sha256", &hex]).unwrap();
    let mut expected = [0xAB; 32];
    for b in expected.iter_mut().skip(1).step_by(2) {
        *b = 0xCD;
    }
    assert_eq!(target_from(&args, "p".into()).pinned_cert_sha256, Some(expected));
}

#[test]
fn malformed_cert_sha256_is_a_cli_error() {
    let err = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--cert-sha256", "abcd"]).unwrap_err();
    assert!(err.to_string().contains("64 hex digits"), "{err}");
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--cert-sha256", &"zz".repeat(32)]).is_err());
}

#[test]
fn udp_is_on_by_default_and_no_udp_turns_it_off() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).udp, Some(UdpOffer::Default));
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--no-udp"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).udp, None);
}

#[test]
fn udp_is_still_accepted_and_changes_nothing() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--udp"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).udp, Some(UdpOffer::Default));
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--udp", "--no-udp"]).is_err());
}

#[test]
fn h264_is_off_by_default_and_h264_turns_it_on() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert!(!target_from(&args, "p".into()).h264);
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--h264"]).unwrap();
    assert!(target_from(&args, "p".into()).h264);
}

#[test]
fn h264_decodes_on_the_cpu_by_default_and_gpu_decode_moves_it_to_the_gpu() {
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).decode, H264Decode::Cpu);
    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--gpu-decode"]).unwrap();
    assert_eq!(target_from(&args, "p".into()).decode, H264Decode::Gpu);
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--cpu-decode"]).is_err());
}

#[test]
fn udp_version_conflicts_with_no_udp() {
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--no-udp", "--udp-version", "2"]).is_err());
}

#[test]
fn udp_version_selects_the_offered_version() {
    for (arg, offer) in [("1", UdpOffer::V1), ("2", UdpOffer::V2), ("3", UdpOffer::V3)] {
        let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--udp-version", arg]).unwrap();
        assert_eq!(target_from(&args, "p".into()).udp, Some(offer), "--udp-version {arg}");
    }
    for bad in ["0", "4", "v2"] {
        assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--udp-version", bad]).is_err(), "{bad}");
    }
}

#[test]
fn log_graphics_raises_only_the_graphics_pipeline_to_debug() {
    use rmstsc::logging::log_filter;
    use tracing::Level;

    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u"]).unwrap();
    assert!(!args.log_graphics);
    let quiet = log_filter(args.log_graphics);
    assert!(quiet.would_enable("rmstsc", &Level::INFO));
    assert!(!quiet.would_enable("ironrdp_egfx::client", &Level::DEBUG));

    let args = Args::try_parse_from(["rmstsc", "h", "--user", "u", "--log-graphics"]).unwrap();
    let graphics = log_filter(args.log_graphics);
    assert!(graphics.would_enable("ironrdp_egfx::client", &Level::DEBUG));
    assert!(!graphics.would_enable("ironrdp_egfx::client", &Level::TRACE));
    // The H.264 decoder and our own frame-path summaries come with it.
    assert!(graphics.would_enable("ironrdp_egfx_native::media_foundation", &Level::DEBUG));
    assert!(!graphics.would_enable("ironrdp_egfx_native::media_foundation", &Level::TRACE));
    assert!(graphics.would_enable("rmstsc_frames", &Level::DEBUG));
    assert!(!graphics.would_enable("rmstsc_frames", &Level::TRACE));
    assert!(!quiet.would_enable("rmstsc_frames", &Level::DEBUG));
    assert!(!quiet.would_enable("ironrdp_egfx_native::media_foundation", &Level::DEBUG));
    // Authentication and connection crates stay at info: their debug output is not audited for secrets.
    for target in ["sspi", "ironrdp_connector", "ironrdp_client", "ironrdp_tokio", "rmstsc_session"] {
        assert!(!graphics.would_enable(target, &Level::DEBUG), "{target} must stay at info");
    }
}

#[test]
fn cert_sha256_conflicts_with_accepting_any_certificate() {
    let hex = "ab".repeat(32);
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--cert-sha256", &hex, "--insecure-accept-any-certificate"]).is_err());
}

#[test]
fn the_own_transport_is_off_by_default_and_asked_for_with_its_port() {
    let target = |extra: &[&str]| {
        let mut argv = vec!["rmstsc", "h", "--user", "u", "--port", "3390"];
        argv.extend_from_slice(extra);
        target_from(&Args::try_parse_from(argv).unwrap(), "p".into()).own_transport
    };
    assert_eq!(target(&[]), None);
    assert_eq!(target(&["--no-own-transport"]), None);
    assert_eq!(target(&["--own-transport"]), Some(rmstsc_session::QuicOffer { port: 4390 }));
    assert_eq!(target(&["--own-transport", "--quic-port", "5000"]), Some(rmstsc_session::QuicOffer { port: 5000 }));
    assert!(Args::try_parse_from(["rmstsc", "h", "--user", "u", "--own-transport", "--no-own-transport"]).is_err());
}

#[test]
fn metrics_name_each_connections_transport() {
    let mut m = Metrics::default();
    assert!(m.transports.is_empty());
    m.record_transport(Some(rmstsc_session::ChosenTransport::Quic));
    m.record_transport(Some(rmstsc_session::ChosenTransport::TcpQuicNotAnswered));
    assert_eq!(m.transports, ["quic", "tcp"]);
    assert!(serde_json::to_string(&m).unwrap().contains(r#""transports":["quic","tcp"]"#));
}

#[test]
fn metrics_count_pauses_apart_from_outages() {
    // A pause that ends, a pause that becomes a lost transport (counted up to the reconnect), and
    // one still open at the stop.
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connected, ms(400));
    m.record(&SessionEvent::Paused, ms(10_000));
    m.record(&SessionEvent::InputReset, ms(16_000));
    m.record(&SessionEvent::Resumed, ms(16_000));
    m.record(&SessionEvent::Paused, ms(20_000));
    m.record(&SessionEvent::Reconnecting { attempt: 1, delay: Duration::ZERO }, ms(92_000));
    m.record(&SessionEvent::Connected, ms(94_000));
    m.record(&SessionEvent::Paused, ms(100_000));
    m.record(&SessionEvent::Stopped(StopReason::UserClosed), ms(101_000));
    assert_eq!(m.pauses_ms, vec![6_000, 72_000, 1_000]);
    assert_eq!(m.outages_ms, vec![2_000], "a pause is no outage");
    assert_eq!(m.reconnect_attempts, 1);
    let json = serde_json::to_string(&m).unwrap();
    assert!(json.contains("\"pauses_ms\""), "{json}");
}

fn quic(connection: usize, round_trip_us: u64, lowest_us: u64, bytes_in: u64, bytes_out: u64, lost: u64) -> rmstsc_session::QuicStats {
    rmstsc_session::QuicStats {
        connection,
        round_trip: Duration::from_micros(round_trip_us),
        min_round_trip: Duration::from_micros(lowest_us),
        bytes_in,
        bytes_out,
        lost_packets: lost,
        sent_packets: 1_000,
        path_mtu: 1452,
    }
}

#[test]
fn metrics_record_the_quic_connections_figures_over_its_connections() {
    let mut m = Metrics::default();
    m.record_quic(quic(1, 6_000, 2_500, 10_000, 1_000, 2));
    m.record_quic(quic(1, 5_000, 2_000, 30_000, 3_000, 5));
    // A new connection (a probe's, after a restarted server) counts from zero again, even upwards.
    m.record_quic(quic(2, 4_000, 3_000, 40_000, 4_000, 1));
    assert_eq!(m.round_trip_ms_last, Some(4.0), "the smoothed estimate");
    assert_eq!(m.round_trip_ms_min, Some(2.0), "the lowest of the run");
    assert_eq!((m.bytes_in, m.bytes_out, m.lost_packets), (70_000, 7_000, 6));
    // A TCP connection after QUIC: all its bytes count.
    m.record_link(link(10, 500, 50));
    assert_eq!((m.bytes_in, m.bytes_out), (70_500, 7_050));
    let json = serde_json::to_string(&m).unwrap();
    assert!(json.contains("\"lost_packets\":6"), "{json}");
}

#[test]
fn metrics_name_the_latest_transport() {
    let mut m = Metrics::default();
    assert!(serde_json::to_string(&m).unwrap().contains(r#""transport":null"#));
    m.observe(&SessionEvent::Connected, ms(400), None);
    assert_eq!(m.transport.as_deref(), Some("tcp"), "without the own transport, TCP");
    assert!(m.transports.is_empty(), "listed only with the own transport");
    m.record_transport(Some(rmstsc_session::ChosenTransport::Quic));
    assert_eq!(m.transport.as_deref(), Some("quic"));
    m.record_transport(Some(rmstsc_session::ChosenTransport::TcpQuicNotAnswered));
    assert_eq!(m.transport.as_deref(), Some("tcp"));
    assert!(serde_json::to_string(&m).unwrap().contains(r#""transport":"tcp""#));
}

/// Frames on streams of their own need a sink: the headless client has one that decodes and
/// counts, with the own transport only (otherwise the framebuffer composes as always).
#[test]
fn the_headless_client_has_a_counting_sink_with_the_own_transport_only() {
    let target = |extra: &[&str]| {
        let mut argv = vec!["rmstsc", "h", "--user", "u"];
        argv.extend_from_slice(extra);
        target_from(&Args::try_parse_from(argv).unwrap(), "p".into())
    };
    assert!(target(&[]).graphics.is_none());
    let t = target(&["--own-transport"]);
    let sinks = t.graphics.expect("a sink with the own transport");
    let mut sink = sinks.create();
    sink.start_frame();
    sink.end_frame();
    assert_eq!(rmstsc::sink::frames_composed(), 1);
}
