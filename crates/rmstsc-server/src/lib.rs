//! A standalone RDP server built on `ironrdp-server` (plan 5). Task 1: TLS with CredSSP, a kept
//! self-signed certificate, the logon rule, the address filter, slowed-down failed logons and the
//! reconnect cookie, with a moving test pattern in place of the screen.
//!
//! [`Server`] is not `Send` (IronRDP's server is not): run it on a current-thread runtime.

pub mod address;
mod auth;
mod certificate;
mod hooks;
mod listen;
pub mod pattern;
mod stats;
pub mod throttle;

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use ironrdp_server::{ConnectionPolicy, RdpServer, ServerAutoReconnect};
use tracing::{info, warn};

pub use address::AddressPolicy;
pub use auth::Authentication;
pub use certificate::{default_data_dir, format_sha256};
pub use ironrdp_server::Credentials;
pub use stats::ServerStats;
pub use throttle::ThrottlePolicy;

/// The port the server listens on by default: 3389 belongs to Windows' own Remote Desktop service.
pub const DEFAULT_PORT: u16 = 3390;

/// Everything the server is started with.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Addresses to listen on. An IPv6 address takes IPv6 clients only, so IPv4 needs its own.
    pub listen: Vec<SocketAddr>,
    /// Which client addresses may connect.
    pub address_policy: AddressPolicy,
    /// Where the certificate is kept.
    pub data_dir: PathBuf,
    pub authentication: Authentication,
    /// The test pattern's size.
    pub desktop_width: u16,
    pub desktop_height: u16,
    /// How repeated failed logons from one address are slowed down.
    pub throttle: ThrottlePolicy,
}

impl ServerConfig {
    /// Both wildcard addresses (IPv4 and IPv6) on `port`, private networks only, Windows accounts
    /// restricted to the current user, a 1280x720 pattern.
    pub fn new(port: u16, data_dir: PathBuf) -> Self {
        Self {
            listen: vec![
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
                SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
            ],
            address_policy: AddressPolicy::PrivateNetworks,
            data_dir,
            authentication: Authentication::WindowsCurrentUser,
            desktop_width: 1280,
            desktop_height: 720,
            throttle: ThrottlePolicy::default(),
        }
    }
}

/// A bound server, ready to run.
pub struct Server {
    rdp: RdpServer,
    source: listen::Listeners,
    local_addrs: Vec<SocketAddr>,
    certificate_sha256: [u8; 32],
    certificate_created: bool,
    certificate_path: PathBuf,
    stats: Arc<ServerStats>,
}

impl Server {
    /// Reads or makes the certificate, binds the listeners and builds the server. With the default
    /// wildcard pair, an IPv6 listener that cannot be bound (no IPv6 on the machine) is skipped
    /// with a warning; any other bind failure is an error.
    pub async fn bind(config: ServerConfig) -> anyhow::Result<Self> {
        if matches!(config.authentication, Authentication::WindowsCurrentUser) && !cfg!(windows) {
            anyhow::bail!("checking Windows accounts is possible on Windows only; this server cannot run here");
        }
        anyhow::ensure!(!config.listen.is_empty(), "no address to listen on");

        let identity = certificate::load_or_create(&config.data_dir)?;

        let mut listeners = Vec::new();
        let mut local_addrs = Vec::new();
        let several = config.listen.len() > 1;
        for addr in &config.listen {
            match listen::bind(*addr) {
                Ok(listener) => {
                    local_addrs.push(listener.local_addr().context("listener address")?);
                    listeners.push(listener);
                }
                Err(error) if several && addr.is_ipv6() && addr.ip().is_unspecified() => {
                    warn!(%addr, error = format_args!("{error:#}"), "not listening on IPv6");
                }
                Err(error) => return Err(error),
            }
        }
        anyhow::ensure!(!listeners.is_empty(), "no listener could be bound");

        let stats = Arc::new(ServerStats::default());
        let throttle = Arc::new(Mutex::new(throttle::LogonThrottle::new(config.throttle)));

        let mut random_bits = [0u8; 16];
        getrandom::fill(&mut random_bits).map_err(|e| anyhow::anyhow!("no random numbers for the reconnect cookie: {e}"))?;
        let logon_id = getrandom::u32().map_err(|e| anyhow::anyhow!("no random numbers for the reconnect cookie: {e}"))?;

        let validator: Arc<dyn ironrdp_server::CredentialValidator> = match &config.authentication {
            Authentication::WindowsCurrentUser => Arc::new(auth::CurrentUserValidator),
            Authentication::FixedForTests { allowed_user, .. } => {
                Arc::new(auth::FixedValidator { allowed_user: allowed_user.clone() })
            }
        };

        let mut rdp = RdpServer::builder()
            .with_addr(local_addrs[0])
            .with_hybrid(identity.acceptor, identity.public_key)
            .with_input_handler(hooks::InputCounter { stats: stats.clone() })
            .with_display_handler(pattern::PatternDisplay::new(config.desktop_width, config.desktop_height))
            .with_cliprdr_factory(None)
            .with_sound_factory(None)
            .with_connection_handler(Some(Box::new(hooks::Hooks { throttle: throttle.clone(), stats: stats.clone() })))
            // One session at a time. A client that authenticates while a session is live replaces
            // it: since only the allowed user can authenticate, that is the same user coming back
            // (typically reconnecting after a dropped link that the old session has not noticed
            // yet). `Queue` would leave that client hanging until the dead session times out.
            .with_connection_policy(ConnectionPolicy::Preempt)
            .with_credential_validator(Some(validator))
            .with_auto_reconnect_cookie(Some(ServerAutoReconnect { logon_id, random_bits }))
            .build();

        match &config.authentication {
            Authentication::WindowsCurrentUser => {
                #[cfg(windows)]
                {
                    rdp.set_credentials(None);
                    rdp.set_credssp_backend(ironrdp_server::CredsspBackend::Windows);
                }
            }
            Authentication::FixedForTests { accounts, .. } => {
                // Not `set_credentials`, which logs the credentials it is given at debug level.
                rdp.set_credential_list(accounts.clone());
            }
        }

        let source = listen::Listeners::new(listeners, config.address_policy, throttle, stats.clone());
        Ok(Self {
            rdp,
            source,
            local_addrs,
            certificate_sha256: identity.sha256,
            certificate_created: identity.created,
            certificate_path: identity.cert_path,
            stats,
        })
    }

    /// The addresses the server listens on (with the real port when 0 was asked for).
    pub fn local_addrs(&self) -> &[SocketAddr] {
        &self.local_addrs
    }

    /// SHA-256 over the certificate, as the client shows it (see [`format_sha256`]).
    pub fn certificate_sha256(&self) -> [u8; 32] {
        self.certificate_sha256
    }

    /// The certificate was made by this run rather than read from the data directory.
    pub fn certificate_created(&self) -> bool {
        self.certificate_created
    }

    pub fn certificate_path(&self) -> &std::path::Path {
        &self.certificate_path
    }

    pub fn stats(&self) -> Arc<ServerStats> {
        self.stats.clone()
    }

    /// Serves clients until the future is dropped or a fatal error occurs.
    pub async fn run(mut self) -> anyhow::Result<()> {
        info!(addresses = ?self.local_addrs, "listening");
        self.rdp.serve(&mut self.source).await.context("the server stopped")
    }
}
