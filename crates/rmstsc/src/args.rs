use std::path::PathBuf;

use rmstsc_session::{Secret, Target};

/// The password is deliberately not an option: it is read from `RMSTSC_PASSWORD`.
#[derive(clap::Parser, Debug)]
pub struct Args {
    pub host: String,
    #[arg(long, default_value_t = 3389)]
    pub port: u16,
    #[arg(long)]
    pub user: String,
    #[arg(long)]
    pub domain: Option<String>,
    #[arg(long, default_value_t = 1280)]
    pub width: u16,
    #[arg(long, default_value_t = 720)]
    pub height: u16,
    /// Stop after this many seconds (0 = run until Ctrl+C).
    #[arg(long, default_value_t = 0)]
    pub duration: u64,
    /// Write metrics JSON here on exit.
    #[arg(long)]
    pub metrics: Option<PathBuf>,
}

pub fn target_from(args: &Args, password: String) -> Target {
    Target {
        host: args.host.clone(),
        port: args.port,
        username: args.user.clone(),
        domain: args.domain.clone(),
        password: Secret::new(password),
        width: args.width,
        height: args.height,
    }
}
