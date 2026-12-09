# rust-mstsc

A headless Rust RDP client built on IronRDP's client engine. It survives link drops with backoff, falls back to a credential reconnect when the server's reconnect cookie is gone, and stops for the right reasons (wrong password, server logoff, attempts exhausted). It is proven by fault-injection tests on x64 and ARM64 Windows. See [docs/05-roadmap.md](docs/05-roadmap.md) for the plan.

## Build

```powershell
just check   # cargo check on x64 and ARM64, plus clippy
just test    # unit and supervisor tests
just e2e     # end-to-end reconnect tests against the chaos proxy
```

## Run

The password is read only from the `RMSTSC_PASSWORD` environment variable. It is never a command-line option.

```powershell
$env:RMSTSC_PASSWORD = '<password>'
cargo run -p rmstsc -- <host> --user <name> --duration 60 --metrics metrics.json
```

Options: `--port` (3389), `--domain`, `--width` (1280), `--height` (720), `--duration` seconds (0 = until Ctrl+C), `--metrics` path for a JSON summary written on exit.

Security options (both off by default; each logs a warning when used):

- By default the server certificate is validated against the Windows trust store and only NLA (CredSSP) security is offered, so a man-in-the-middle cannot capture the password. Connect by the name in the server's certificate.
- `--insecure-accept-any-certificate` skips certificate validation (needed for servers with self-signed certificates). The password can then be stolen by anyone on the network path.
- `--allow-tls-only` also offers plain TLS security without NLA, for servers that do not support NLA. The password is then sent in the graphical login after the TLS handshake.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Closed by the user (Ctrl+C) or `--duration` reached |
| 2 | Authentication failed (not retried) |
| 3 | Protocol negotiation failed, certificate rejected, or the server rejected the login without a clear authentication error (not retried before a first successful connection) |
| 4 | Server closed the session |
| 5 | Reconnect attempts exhausted or outage too long |
| 64 | `RMSTSC_PASSWORD` is not set |

## Manual check against a real Windows host

1. Start a session with `--metrics metrics.json` and no `--duration`.
2. Disable the host's network adapter (or yours) for about 5 seconds, then re-enable it.
3. Confirm the log shows `reconnecting` followed by `connected`.
4. Press Ctrl+C and confirm `metrics.json` has exactly one entry in `outages_ms`.
