# Transport Resilience Implementation Plan (plan 4)

> **Status: in progress (2026-12-10).** Tasks 1 and 2 are done. Decision 1 (the fork) was answered
> "Yes, switch" by the user on 2026-12-10; see "Decisions" at the end.

**Goal:** The client notices a dead link in seconds instead of minutes, reconnects the moment the
network is back, shows round-trip time and traffic in the connection-info panel, and uses RDP's UDP
transport where the server offers it. Every rule of plans 1 and 2 still holds.

**What plan 1 and 2 left open** (`CLAUDE.md`, "Known limits"; `docs/verification.md`):

1. A silently dead link is noticed only when TCP gives up, which can take minutes.
2. After a long drop, reconnecting waits on backoff (up to about 15 s) although the network is back;
   on the real host this cost 16.8 s.
3. The info panel has no round-trip time and no traffic numbers: the test VM sent no network
   measurements in three sessions.
4. Sessions are TCP only.
5. The server's disconnect code is recovered by looking up IronRDP's description text.

## Facts checked while writing this plan (2026-12-10, IronRDP at `5f0c63d`)

- IronRDP opens the socket itself: `connect_tcp` in `crates/ironrdp-client/src/rdp.rs` calls
  `TcpStream::connect` and wraps the stream at once. There is no hook, no way to pass a connected
  stream in, and no socket option is set. So keepalive, kernel round-trip time and byte counts all
  need a change in IronRDP.
- `ironrdp-echo` implements the ECHO channel, where the **server** asks and the client answers. It
  is not a probe the client can send. The statement in `CLAUDE.md` stands.
- `RdpOutputEvent::NetworkCharacteristics` exists and is already shown when a server sends it; the
  test VM never did.
- `ironrdp-client` has a `udp` feature (`ConfigBuilder::with_udp_transport(true)`,
  `with_udp_offer_version`): reliable MS-RDPEUDP / RDPEUDP2 only, with fallback to TCP when the UDP
  bootstrap fails. We do not enable it today.
- The fork `koderi-dp/Iron-rdp` (`master`) is the pinned commit plus three upstream commits; it has
  no changes of ours yet.
- The local address the OS would use to reach the server can be read with safe, portable `std`
  code: bind a UDP socket, `connect` it to the server address (this sends nothing), read
  `local_addr`. With no route, `connect` fails.

## Global Constraints

- Plans 1 and 2 constraints stay: no password in arguments, logs or metrics; a wrong password is
  never retried; the reconnect cookie stays inside IronRDP; `unsafe` only in `rmstsc-platform`;
  OS-specific code only there, with a fallback; tests first; no test weakened.
- IronRDP is always pinned by commit, also when the source is the fork.
- A change to IronRDP is kept small and written so it can be proposed upstream.
- CI minutes are limited: no new CI jobs.

## Task 1: Reconnect at once when the network returns (no IronRDP change)

**Files:** `crates/rmstsc-session/src/network.rs` (new), `supervisor.rs`, `lib.rs`,
`tests/supervisor.rs`; `crates/rmstsc/src/main.rs`; `crates/rmstsc-gui/src/session.rs`.

- [x] `NetworkChanges`: a cloneable counter plus notifier. `signal()` records a change;
  the supervisor reads `count()` and waits on `changed()`.
- [x] Supervisor: remember the count when an attempt starts. Before a backoff wait, skip the wait
  if the count has moved since then; during the wait, a change ends it. Both waits (fresh run and
  cookie prompt) behave the same. The attempt and outage budgets are unchanged, so a flapping
  network cannot cause unlimited attempts.
- [x] `route_changed(before, after)`: pure rule. A change is a route that appears or a different
  local address; a route that disappears is not (there is nothing to connect over).
- [x] `watch_route(server, changes, interval)`: polls the local address once a second with the UDP
  socket method and signals changes. The server address is resolved once and kept, so the probe
  needs no DNS while the network is down.
- [x] Tests first: supervisor tests with the scripted engine and paused time (a change during the
  wait starts the next attempt at once; a change during the failed attempt skips the wait; no
  change keeps the full delay); unit tests for `route_changed`; a test that the probe reports a
  local address for a loopback server.
- [x] Wire into `rmstsc` and `rmstsc-gui`.
- [ ] Hand check on the real host: Wi-Fi off for 75 s, then on; reconnect time after the radio is
  back, compared with 16.8 s. Record in `docs/verification.md`.

Commit: `feat: reconnect at once when the network returns`

Done 2026-12-10 except the hand check: `just check` clean, 189 tests pass (11 new). What the
route probe reports on Windows while Wi-Fi is off is not yet observed; the hand check covers it.

## Task 2: Socket hook in IronRDP (fork) and the switch to it

- [x] In the fork, on a branch from the pinned commit: `ConfigBuilder::with_tcp_stream_hook`, a
  callback `Fn(&tokio::net::TcpStream) -> io::Result<()>` called for every TCP stream right after
  it connects (direct connections and redirection targets). No other behaviour change. One test.
- [x] Workspace: point the IronRDP dependencies at the fork, pinned to that commit. `just check`,
  `just test`, `just e2e` unchanged and green.
- [x] Update the pin rule in `CLAUDE.md` and the risk list in the roadmap.

Commit (fork): `feat(client): hook for a freshly connected TCP stream`.
Commit (here): `build: IronRDP from our fork, pinned`

Done 2026-12-10. Fork branch `rmstsc/tcp-stream-hook`, commits `4ca65a4` (hook and test) and
`a552b06` (rustfmt); the workspace is pinned to `a552b067fb1174aafaac532402e3eefe25801019`.
`Cargo.lock` changed only in its source lines. `just check` clean, 189 tests, 13 end-to-end pass.
The hook is not yet used by our code and not yet proposed upstream.

## Task 3: Fast dead-link detection

- [x] `rmstsc-platform` (`link.rs`, `windows/link.rs`): `apply_liveness` sets TCP keepalive through
  `socket2` (idle 5 s, interval 1 s, 5 probes, so an idle dead link ends in about 10 s) and bounds
  unacknowledged data to 15 s: `TCP_USER_TIMEOUT` on Linux (`socket2`), `TCP_MAXRT` on Windows
  (`setsockopt`, the one new `unsafe` block pair, with tests). Other systems get keepalive only.
- [x] `rmstsc-session`: the engine installs the hook from task 2 for every session socket. A
  failure to set the options is logged and the connection goes on.
- [x] Tests first: the settings are read back from a real loopback socket, in the platform crate
  and through the engine's hook.
- [ ] Not done, and not possible as planned: a `rmstsc-chaos` test with a fault that swallows
  packets. The proxy is a second TCP connection on this machine, so its kernel answers keepalive
  probes and acknowledges data whatever the proxy does. A dead link needs a real one.
- [ ] Hand check: cut the network on the VM side (no FIN, no RST) and time the reconnect card,
  once with an idle desktop and once while typing.
- [ ] `--silence-timeout` keeps its "off by default" wording until the hand check is done.

Commit: `feat: TCP keepalive and retransmission bound on the session socket`

Done 2026-12-10 except the hand check: `just check` clean, 196 tests and 13 end-to-end pass. A 75 s
headless session against the test VM stayed up (one connect, no reconnect, no warning), so the
settings do not disturb a healthy idle link.

## Task 4: Round-trip time and traffic in the info panel

- [x] `rmstsc-platform`: `link_stats` reads round-trip time and bytes in and out from the kernel
  (`SIO_TCP_INFO` on Windows, `TCP_INFO` on Linux, nothing elsewhere).
- [x] `rmstsc-session`: `SharedLink` keeps a duplicate of the session socket (from the hook) and
  releases it when the engine run ends, before the supervisor hears `Ended`. While a duplicate is
  held the OS keeps the connection open, so the release is tested (unit and end-to-end).
- [x] Info panel, NETWORK section: "Round-trip time", "Receiving" and "Sending" (rate and total);
  "—" while reconnecting or where the OS reports nothing.
- [x] `rmstsc` metrics: `round_trip_ms_min`, `round_trip_ms_last`, `bytes_in`, `bytes_out`.
- [ ] Hand check: open the panel in a session and look at the three rows while idle and while
  dragging a window.

Commit: `feat: round-trip time and traffic from the session socket`

Done 2026-12-10 except the hand check: `just check` clean, 210 tests and 14 end-to-end pass. Against
the test VM (20 s, headless): round trip 10.9 ms at best and 30.4 ms at the end, 466 kB received,
11 kB sent; `ping` to the same host measured 4 to 7 ms. TCP's figure is its smoothed estimate and
includes the server's delayed acknowledgements, so it reads higher than `ping`. The Linux reader is
compiled and linted here but has run only in CI. Known small errors: the headless totals miss up to
a second of traffic at the end of each connection, and the panel can show the dead socket's last
values for a moment during a cookie reconnect.

## Task 5: UDP transport, enabled and measured

- [ ] Enable the `udp` feature; `--no-udp` in both binaries; default on.
- [ ] Find out how IronRDP reports that the UDP transport is up, and show "Transport: TCP" or
  "TCP + UDP" in the info panel. If nothing reports it, that is a second small fork change.
- [ ] Measure against the test VM (does it accept UDP at all, which version) and record it. If the
  UDP path makes sessions less stable or reconnects slower, the default becomes off.
- [ ] e2e: the reconnect tests pass with UDP on (the test server has no UDP; this checks fallback).

Commit: `feat: RDP UDP transport where the server offers it`

## Task 6: Server error codes (fork) and connect phases

- [ ] Fork: carry the Set Error Info code through `GracefulDisconnectReason` (or a new output
  event). Here: classify by code; delete the description lookup table and keep its tests, changed
  to codes.
- [ ] Connect timeouts per phase where IronRDP's events let us tell phases apart (TCP: 5 s today;
  TLS and NLA share one 15 s budget). Shorten only with a measurement that shows it is safe.

Commit: `feat: classify disconnects by the server's error code`

## Task 7: Verification and docs

- [ ] `just check`, `just test`, `just e2e`; CI green on all three runners.
- [ ] Hand checks from tasks 1, 3, 4 and 5 in `docs/verification.md`.
- [ ] `CLAUDE.md`: remove the fixed "Known limits", update "State and next". `README.md`: new flags.

## Decisions

1. **Switch the workspace to the fork** (tasks 2 to 6 depend on it). Proposed: yes, pinned by
   commit, with the hook as the fork's first change, also proposed upstream. **Decided: yes
   (user, 2026-12-10).** Proposing the hook upstream is not done and needs its own yes.
2. **Kill a session when its local address disappears?** Proposed: no. A short Wi-Fi drop that
   returns with the same address keeps the TCP connection today (`docs/verification.md`), and
   keepalive (task 3) covers a link that stays dead. Open.
