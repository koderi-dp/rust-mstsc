//! `rmstsc-chaos-relay`: the chaos relays as a program, for hand checks against a real server.
//!
//! It puts a TCP relay ([`ChaosProxy`]) and a UDP relay ([`UdpChaos`]) on loopback in front of a
//! server, with a delay each way and, on UDP (where the own transport's QUIC runs), a rate limit
//! with a queue bounded in time. The client then connects to `127.0.0.1` at the printed ports.
//!
//! ```text
//! rmstsc-chaos-relay --upstream 192.168.8.201 --tcp-port 3390 --quic-port 4390 \
//!     --rate-mbit 5 --delay-ms 10 --queue-ms 50 --seconds 60
//! ```
//!
//! It prints `tcp <address>` and `udp <address>` once listening, then once a second the UDP
//! relay's counters as `counters ...`, and ends after `--seconds`. Nothing it relays is read or
//! logged; it only counts.

use std::net::{IpAddr, SocketAddr};
use std::process::ExitCode;
use std::time::Duration;

use rmstsc_chaos::{ChaosProxy, UdpChaos};

struct Options {
    upstream: IpAddr,
    tcp_port: u16,
    quic_port: u16,
    rate_mbit: Option<f64>,
    delay: Duration,
    queue: Duration,
    loss: f64,
    seconds: u64,
}

const USAGE: &str = "usage: rmstsc-chaos-relay --upstream <IP> --tcp-port <PORT> --quic-port <PORT> \
[--rate-mbit <MBIT/S>] [--delay-ms <MS each way>] [--queue-ms <MS>] [--loss <PERCENT>] [--seconds <N>]";

fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut upstream = None;
    let mut tcp_port = None;
    let mut quic_port = None;
    let mut options = Options {
        upstream: IpAddr::from([127, 0, 0, 1]),
        tcp_port: 0,
        quic_port: 0,
        rate_mbit: None,
        delay: Duration::ZERO,
        queue: Duration::from_millis(50),
        loss: 0.0,
        seconds: 60,
    };
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let bad = |what: &str| format!("{flag}: not {what}: {value}");
        match flag.as_str() {
            "--upstream" => upstream = Some(value.parse().map_err(|_| bad("an IP address"))?),
            "--tcp-port" => tcp_port = Some(value.parse().map_err(|_| bad("a port"))?),
            "--quic-port" => quic_port = Some(value.parse().map_err(|_| bad("a port"))?),
            "--rate-mbit" => options.rate_mbit = Some(value.parse().map_err(|_| bad("a number"))?),
            "--delay-ms" => options.delay = Duration::from_millis(value.parse().map_err(|_| bad("milliseconds"))?),
            "--queue-ms" => options.queue = Duration::from_millis(value.parse().map_err(|_| bad("milliseconds"))?),
            "--loss" => options.loss = value.parse().map_err(|_| bad("a number"))?,
            "--seconds" => options.seconds = value.parse().map_err(|_| bad("a number of seconds"))?,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    options.upstream = upstream.ok_or("--upstream is required")?;
    options.tcp_port = tcp_port.ok_or("--tcp-port is required")?;
    options.quic_port = quic_port.ok_or("--quic-port is required")?;
    Ok(options)
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(options)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(options: Options) -> std::io::Result<()> {
    let tcp = ChaosProxy::start(SocketAddr::new(options.upstream, options.tcp_port)).await?;
    tcp.set_delay(options.delay, options.delay);
    let udp = UdpChaos::start(SocketAddr::new(options.upstream, options.quic_port)).await?;
    udp.set_delay(options.delay, options.delay);
    // Mbit/s as in the plan's tables (10^6 bits a second), of UDP payload.
    let bits = options.rate_mbit.map(|mbit| (mbit * 1_000_000.0).round() as u64);
    udp.set_rate_limit(bits, options.queue);
    udp.set_loss(options.loss);
    println!("tcp {}", tcp.addr());
    println!("udp {}", udp.addr());
    println!(
        "limits rate_mbit={} delay_ms_each_way={} queue_ms={} loss_percent={}",
        options.rate_mbit.map_or_else(|| "none".to_owned(), |mbit| mbit.to_string()),
        options.delay.as_millis(),
        options.queue.as_millis(),
        options.loss
    );
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.tick().await;
    for _ in 0..options.seconds {
        tick.tick().await;
        let c = udp.counters();
        println!(
            "counters down_datagrams={} down_bytes={} up_datagrams={} up_bytes={} dropped_queue={} dropped_loss={} dropped_total={}",
            c.to_client.datagrams,
            c.to_client.bytes,
            c.to_upstream.datagrams,
            c.to_upstream.bytes,
            c.dropped.queue,
            c.dropped.loss,
            c.dropped.total()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>().into_iter()
    }

    #[test]
    fn the_plans_limited_link_parses() {
        let options = parse(args(&[
            "--upstream", "192.168.8.201", "--tcp-port", "3390", "--quic-port", "4390", "--rate-mbit", "5", "--delay-ms", "10",
            "--queue-ms", "50",
        ]))
        .expect("parses");
        assert_eq!(options.upstream, IpAddr::from([192, 168, 8, 201]));
        assert_eq!((options.tcp_port, options.quic_port), (3390, 4390));
        assert_eq!(options.rate_mbit, Some(5.0));
        assert_eq!(options.delay, Duration::from_millis(10));
        assert_eq!(options.queue, Duration::from_millis(50));
        assert_eq!(options.seconds, 60);
    }

    #[test]
    fn the_upstream_and_both_ports_are_required() {
        assert!(parse(args(&["--tcp-port", "3390", "--quic-port", "4390"])).is_err());
        assert!(parse(args(&["--upstream", "10.0.0.1", "--quic-port", "4390"])).is_err());
        assert!(parse(args(&["--upstream", "10.0.0.1", "--tcp-port", "3390"])).is_err());
        assert!(parse(args(&["--upstream", "10.0.0.1", "--tcp-port", "3390", "--quic-port", "4390", "--bogus", "1"])).is_err());
    }
}
