use tracing_subscriber::filter::{LevelFilter, Targets};

/// Log filter for the client: info everywhere, plus debug for IronRDP's graphics pipeline
/// (`ironrdp_egfx`) when `log_graphics` is set. That crate logs the advertised and
/// server-confirmed codecs (AVC420, AVC444) at debug level.
///
/// There is deliberately no general log-level option: the debug output of the
/// authentication and connection crates is not audited for secrets.
pub fn log_filter(log_graphics: bool) -> Targets {
    let filter = Targets::new().with_default(LevelFilter::INFO);
    if log_graphics {
        filter.with_target("ironrdp_egfx", LevelFilter::DEBUG)
    } else {
        filter
    }
}
