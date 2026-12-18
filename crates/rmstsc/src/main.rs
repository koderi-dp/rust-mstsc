use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use rmstsc::args::{Args, target_from};
use rmstsc::metrics::Metrics;
use rmstsc_resilience::{Backoff, Limits, ReconnectController, StopReason};
use rmstsc_session::{IronRdpEngine, NetworkChanges, SessionEvent, Supervisor, watch_route};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const EXIT_NO_PASSWORD: u8 = 64;
/// How often the round-trip time and the byte counters are read for the metrics.
const LINK_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

fn exit_code(reason: StopReason) -> u8 {
    match reason {
        StopReason::UserClosed => 0,
        StopReason::AuthFailed => 2,
        StopReason::NegotiationFailed | StopReason::ConnectRejected | StopReason::CertificateRejected => 3,
        StopReason::ServerClosed(_) => 4,
        StopReason::AttemptsExhausted | StopReason::OutageTooLong => 5,
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let Ok(password) = std::env::var("RMSTSC_PASSWORD") else {
        eprintln!("RMSTSC_PASSWORD is not set");
        return ExitCode::from(EXIT_NO_PASSWORD);
    };
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .with(rmstsc::logging::log_filter(args.log_graphics))
            .init();
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("cannot start runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args, password)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args, password: String) -> anyhow::Result<u8> {
    let target = target_from(&args, password);
    let network = NetworkChanges::default();
    let engine = IronRdpEngine::new(&target)?.with_network_changes(network.clone());
    let link = engine.link();
    let own_transport = engine.own_transport();
    let _route_watch = watch_route(target.host.clone(), target.port, network.clone());
    drop(target);
    let controller = ReconnectController::new(Backoff::default(), Limits::default());
    let supervisor = Supervisor::new(engine, controller).with_network_changes(network);

    let close = CancellationToken::new();
    {
        let close = close.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                close.cancel();
            }
        });
    }
    if args.duration > 0 {
        let close = close.clone();
        let secs = args.duration;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            close.cancel();
        });
    }

    let start = Instant::now();
    let (tx, mut rx) = mpsc::channel(256);
    let sup = tokio::spawn(supervisor.run(tx, close));

    let mut metrics = Metrics::default();
    let mut link_sample = tokio::time::interval(LINK_SAMPLE_INTERVAL);
    link_sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let event = tokio::select! {
            event = rx.recv() => event,
            _ = link_sample.tick() => {
                if let Some(stats) = link.stats() {
                    metrics.record_link(stats);
                }
                continue;
            }
        };
        let Some(event) = event else { break };
        metrics.record(&event, start.elapsed());
        if let (SessionEvent::Connected, Some(own)) = (&event, &own_transport) {
            metrics.record_transport(own.current());
            tracing::info!(transport = ?own.current(), "transport");
        }
        match &event {
            // The headless client sends no input, so there is no input state to reset.
            // Not reported: the headless client does not ask about certificates.
            SessionEvent::FrameReady | SessionEvent::InputReset | SessionEvent::Pointer(_) | SessionEvent::CertificateRejected(_) => {}
            SessionEvent::Connecting { attempt } => tracing::info!(attempt, "connecting"),
            SessionEvent::Connected => tracing::info!("connected"),
            SessionEvent::Paused => tracing::info!("paused: no packet from the server; the session is kept"),
            SessionEvent::Resumed => tracing::info!("resumed"),
            SessionEvent::Reconnecting { attempt, delay } => {
                tracing::info!(attempt, delay_ms = delay.as_millis(), "reconnecting");
            }
            // The server's reason in one sentence: logged off, disconnected, replaced, ...
            SessionEvent::Stopped(reason @ StopReason::ServerClosed(why)) => tracing::info!(?reason, "stopped: {why}"),
            SessionEvent::Stopped(reason) => tracing::info!(?reason, "stopped"),
        }
    }
    // Write the metrics even if the supervisor task failed.
    let joined = sup.await;
    if let Some(path) = &args.metrics {
        std::fs::write(path, serde_json::to_string_pretty(&metrics)?)?;
    }
    Ok(exit_code(joined?))
}
