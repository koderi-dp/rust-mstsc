#![allow(clippy::unwrap_used)]

use std::process::Command;
use std::time::Duration;

use clap::Parser;
use rmstsc::args::{Args, target_from};
use rmstsc::metrics::Metrics;
use rmstsc_resilience::StopReason;
use rmstsc_session::{Frame, SessionEvent};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn metrics_records_outage_duration() {
    let mut m = Metrics::default();
    m.record(&SessionEvent::Connecting { attempt: 0 }, ms(0));
    m.record(&SessionEvent::Connected, ms(400));
    m.record(&SessionEvent::Frame(Frame { width: 1, height: 1, pixels: vec![0] }), ms(500));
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
