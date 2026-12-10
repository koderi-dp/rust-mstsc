use tracing_subscriber::filter::{LevelFilter, Targets};

/// Log targets `--log-graphics` raises to debug: IronRDP's graphics pipeline (`ironrdp_egfx`; it
/// logs the advertised and server-confirmed codecs, AVC420 and AVC444, and one line per graphics
/// frame), its H.264 decoders (`ironrdp_egfx_native`), and our own once-a-second summaries of the
/// frame path (`rmstsc_frames`). `Targets` matches by prefix, so `ironrdp_egfx` alone would cover
/// the decoders too; they are named so that does not depend on the crate names.
const GRAPHICS_TARGETS: [&str; 3] = ["ironrdp_egfx", "ironrdp_egfx_native", "rmstsc_frames"];

/// Log filter for the client: info everywhere, plus debug for the graphics targets above when
/// `log_graphics` is set.
///
/// There is deliberately no general log-level option: the debug output of the
/// authentication and connection crates is not audited for secrets.
pub fn log_filter(log_graphics: bool) -> Targets {
    let filter = Targets::new().with_default(LevelFilter::INFO);
    if log_graphics {
        filter.with_targets(GRAPHICS_TARGETS.map(|target| (target, LevelFilter::DEBUG)))
    } else {
        filter
    }
}
