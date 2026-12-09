# rust-mstsc

A headless Rust RDP client built on IronRDP's client engine. It survives link drops with backoff, falls back to a credential reconnect when the server's reconnect cookie is gone, and stops for the right reasons (wrong password, server logoff, attempts exhausted). It builds for x64 and ARM64 Windows; the unit and supervisor tests run on both, and the end-to-end fault-injection tests run on x64 only. See [docs/05-roadmap.md](docs/05-roadmap.md) for the plan.

## Build

```powershell
just check   # cargo check on x64 and ARM64, plus clippy
just test    # unit and supervisor tests (all crates)
just e2e     # end-to-end reconnect tests against the chaos proxy (x86_64 only: the test server's crypto provider needs clang-cl on ARM64)
```

## Run

The password is read only from the `RMSTSC_PASSWORD` environment variable. It is never a command-line option. The client keeps its own copy zeroed on drop, but the variable stays in the process environment (removing it needs `unsafe` in edition 2024, which the workspace forbids) and IronRDP keeps a copy in its configuration for the life of the session.

```powershell
$env:RMSTSC_PASSWORD = '<password>'
cargo run -p rmstsc -- <host> --user <name> --duration 60 --metrics metrics.json
```

Options: `--port` (3389), `--domain`, `--width` (1280), `--height` (720), `--duration` seconds (0 = until Ctrl+C), `--silence-timeout` seconds (0 = off), `--metrics` path for a JSON summary written on exit.

Liveness: input keepalive is sent every 10 s so that a dead TCP link fails on write, and a connection attempt that produces no event for 15 s is abandoned. `--silence-timeout <seconds>` (0 = off, the default) additionally treats an established session as lost when the server sends nothing at all for that long. It is off by default because an idle remote desktop sends nothing, and at the pinned IronRDP commit there is no client request that makes a healthy server answer (no Refresh Rect or Suppress Output input, no client-initiated echo), so a quiet-but-healthy session cannot be told from a silently dead link. Turn it on (for example `--silence-timeout 60`) only for links that drop packets without closing the connection, and accept that a session with a static desktop is then reconnected after that time. Without it, a silently dead link is only noticed when TCP gives up, which can take minutes.

Security options (both off by default; each logs a warning when used):

- By default the server certificate is validated (chain and server name) and only NLA (CredSSP) security is offered, so a man-in-the-middle cannot capture the password. Connect by the name in the server's certificate. The TLS backend is rustls; trust roots come from the Windows certificate store through `rustls-native-certs`, which reads only the current user's `Root` store (`Cert:\CurrentUser\Root`) and skips expired roots and roots not valid for server authentication. It does not use the bundled webpki roots, and it does not read the `CA` (intermediate) store, so a server must send its intermediates. A certificate imported into `Cert:\CurrentUser\Root` is therefore trusted; one placed only in `LocalMachine\Root` is trusted only if Windows shows it in the current user's merged `Root` view.
- Self-signed servers: prefer trusting that one certificate in the Windows store (`Import-Certificate -FilePath server.cer -CertStoreLocation Cert:\CurrentUser\Root`, then connect by a name in the certificate) over `--insecure-accept-any-certificate`. Pinning by fingerprint (`--cert-sha256`) is not available: IronRDP's certificate-validation callback only works with its rustls backend, which needs a C-built crypto provider (`ring` or `aws-lc`), while this client uses the native Windows TLS stack (`native-tls`/SChannel) so that it builds for ARM64 without a C toolchain.
- `--insecure-accept-any-certificate` skips certificate validation (needed for servers with self-signed certificates). The password can then be stolen by anyone on the network path.
- `--allow-tls-only` also offers plain TLS security without NLA, for servers that do not support NLA. The password is then sent in the graphical login after the TLS handshake.

Shutdown: Ctrl+C (or `--duration` expiring) asks the session to close and waits at most 5 s for the server to acknowledge. A second Ctrl+C does not force-quit; the process exits on its own after that bound.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Closed by the user (Ctrl+C) or `--duration` reached |
| 1 | Engine construction or runtime error (invalid configuration, cannot start the runtime); the message is printed to stderr |
| 2 | Authentication failed (not retried) |
| 3 | Protocol negotiation failed, certificate rejected, or the server rejected the login without a clear authentication error (not retried before a first successful connection) |
| 4 | Server ended the session deliberately (logoff, administrative disconnect, replaced by another connection, idle or session timeout, access or licensing denial, or a reason the client does not recognise). Recoverable server-side errors (out of memory, a crashed session component, server shutdown or reboot, RDP protocol errors) are retried like a lost link |
| 5 | Reconnect attempts exhausted or outage too long |
| 64 | `RMSTSC_PASSWORD` is not set |

## Manual check against a real Windows host

1. Start a session with `--metrics metrics.json` and no `--duration`.
2. Disable the host's network adapter (or yours) for about 5 seconds, then re-enable it.
3. Confirm the log shows `reconnecting` followed by `connected`.
4. Press Ctrl+C and confirm `metrics.json` has exactly one entry in `outages_ms`.
