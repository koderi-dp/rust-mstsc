use std::fmt;

use ironrdp_client::config::{Config, ConfigBuilder, Destination};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{AutoReconnectDecision, RdpClient, RdpOutputEvent};
use ironrdp_connector::ConnectorErrorKind;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_session::GracefulDisconnectReason;
use rmstsc_resilience::{ConnectFailure, SessionEnd};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::engine::{Engine, EngineEvent, Frame};

/// IronRDP's own cookie-reconnect budget; our supervisor applies the real policy
/// on every prompt, so this only bounds IronRDP's internal counter.
const IRONRDP_RECONNECT_ATTEMPTS: u32 = 20;

/// Holds a password. `Debug` and `Display` print `"***"`.
pub struct Secret(String);

impl Secret {
    pub fn new(s: String) -> Self {
        Self(s)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[derive(Debug)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub domain: Option<String>,
    pub password: Secret,
    pub width: u16,
    pub height: u16,
}

pub struct IronRdpEngine {
    config: Config,
}

impl IronRdpEngine {
    pub fn new(target: &Target) -> anyhow::Result<Self> {
        let mut builder = ConfigBuilder::new()
            .with_destination(Destination::from_parts(target.host.clone(), target.port))
            .with_username(target.username.clone())
            .with_password(target.password.expose())
            .with_desktop_width(target.width)
            .with_desktop_height(target.height)
            .with_client_build(1)
            .with_client_dir(r"C:\")
            .with_platform(MajorPlatformType::WINDOWS)
            .with_client_name("rmstsc")
            .with_graphics_pipeline(true);
        if let Some(domain) = &target.domain {
            builder = builder.with_domain(domain.clone());
        }
        Ok(Self { config: builder.build()? })
    }
}

pub(crate) fn classify_connect_error(kind: &ConnectorErrorKind) -> ConnectFailure {
    use ConnectorErrorKind as K;
    match kind {
        K::Credssp(_) | K::AccessDenied | K::EntraAuth(_) | K::Rdstls(_) => ConnectFailure::Auth,
        K::Negotiation(_) => ConnectFailure::Negotiation,
        K::Encode(_) | K::Decode(_) => ConnectFailure::Protocol,
        // `ConnectorErrorKind` is #[non_exhaustive]; Reason/General/Custom and anything new are treated as retryable.
        _ => ConnectFailure::Network,
    }
}

pub(crate) fn classify_termination(result: &Result<GracefulDisconnectReason, impl Sized>) -> SessionEnd {
    match result {
        Ok(GracefulDisconnectReason::UserInitiated) => SessionEnd::UserClosed,
        Ok(GracefulDisconnectReason::ServerInitiated | GracefulDisconnectReason::Other(_)) => {
            SessionEnd::ServerClosed
        }
        Err(_) => SessionEnd::TransportLost,
    }
}

impl Engine for IronRdpEngine {
    fn start(&self, events: mpsc::Sender<EngineEvent>, close: CancellationToken) -> JoinHandle<()> {
        let config = self.config.clone();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        // `RdpClient::run` is not `Send`, so each run lives on its own thread with a
        // current-thread runtime and a `LocalSet`.
        let thread_events = events.clone();
        let spawned = std::thread::Builder::new().name("rmstsc-ironrdp".into()).spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => {
                    let local = tokio::task::LocalSet::new();
                    local.block_on(&rt, drive(config, thread_events, close));
                }
                Err(e) => {
                    tracing::error!("cannot build runtime for IronRDP engine: {e}");
                    drop(thread_events.blocking_send(EngineEvent::Ended(SessionEnd::ConnectFailed(
                        ConnectFailure::Network,
                    ))));
                }
            }
            let _ = done_tx.send(());
        });
        if let Err(e) = spawned {
            tracing::error!("cannot spawn IronRDP engine thread: {e}");
            drop(events.try_send(EngineEvent::Ended(SessionEnd::ConnectFailed(ConnectFailure::Network))));
            return tokio::spawn(async {});
        }
        tokio::spawn(async move {
            drop(done_rx.await);
        })
    }
}

/// Runs one IronRDP client to completion, translating its output events.
/// Must be called inside a `LocalSet`.
async fn drive(config: Config, events: mpsc::Sender<EngineEvent>, close: CancellationToken) {
    let (out_tx, mut out_rx) = output_channel(64);
    let client = RdpClient::new(config, out_tx).with_auto_reconnect(IRONRDP_RECONNECT_ATTEMPTS);
    let input = client.input_sender();
    let run = tokio::task::spawn_local(client.run());
    let mut close_sent = false;

    let end = loop {
        let event = tokio::select! {
            () = close.cancelled(), if !close_sent => {
                input.request_close();
                close_sent = true;
                continue;
            }
            ev = out_rx.recv() => ev,
        };
        let Some(event) = event else {
            break if close_sent { SessionEnd::UserClosed } else { SessionEnd::TransportLost };
        };
        let forwarded = match event {
            RdpOutputEvent::Connected => Some(EngineEvent::Connected),
            RdpOutputEvent::AutoReconnected => Some(EngineEvent::Reconnected),
            RdpOutputEvent::Image { buffer, width, height } => Some(EngineEvent::Frame(Frame {
                width: width.get(),
                height: height.get(),
                pixels: buffer,
            })),
            RdpOutputEvent::AutoReconnecting { response, .. } => {
                let (tx, rx) = oneshot::channel();
                tokio::task::spawn_local(async move {
                    let decision = if rx.await.unwrap_or(false) {
                        AutoReconnectDecision::Continue
                    } else {
                        AutoReconnectDecision::Stop
                    };
                    let _ = response.send(decision);
                });
                Some(EngineEvent::ReconnectPrompt { respond: tx })
            }
            RdpOutputEvent::ConnectionFailure(e) => {
                break SessionEnd::ConnectFailed(classify_connect_error(e.kind()));
            }
            RdpOutputEvent::Terminated(result) => break classify_termination(&result),
            _ => None,
        };
        if let Some(ev) = forwarded
            && events.send(ev).await.is_err()
        {
            run.abort();
            return;
        }
    };
    drop(events.send(EngineEvent::Ended(end)).await);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn secret_is_redacted() {
        let s = Secret::new("hunter2".into());
        assert_eq!(format!("{s:?}"), "***");
        assert_eq!(s.expose(), "hunter2");
        let t = Target { host: "h".into(), port: 3389, username: "u".into(), domain: None,
                         password: s, width: 800, height: 600 };
        assert!(!format!("{t:?}").contains("hunter2"));
    }
    #[test] fn connect_errors_are_classified() {
        use ironrdp_connector::ConnectorErrorKind as K;
        assert_eq!(classify_connect_error(&K::AccessDenied), ConnectFailure::Auth);
        assert_eq!(classify_connect_error(&K::General), ConnectFailure::Network);
        assert_eq!(classify_connect_error(&K::Reason("x".into())), ConnectFailure::Network);
    }
    #[test] fn engine_builds_from_a_target() {
        let t = Target { host: "127.0.0.1".into(), port: 3389, username: "u".into(), domain: None,
                         password: Secret::new("p".into()), width: 800, height: 600 };
        assert!(IronRdpEngine::new(&t).is_ok());
    }
    #[test] fn terminations_are_classified() {
        use ironrdp_session::GracefulDisconnectReason as R;
        assert_eq!(classify_termination(&Ok::<_, ()>(R::UserInitiated)), SessionEnd::UserClosed);
        assert_eq!(classify_termination(&Ok::<_, ()>(R::ServerInitiated)), SessionEnd::ServerClosed);
        assert_eq!(classify_termination(&Ok::<_, ()>(R::Other("x".into()))), SessionEnd::ServerClosed);
        assert_eq!(classify_termination(&Err::<R, _>(())), SessionEnd::TransportLost);
    }
}
