# rust-mstsc

A Rust replacement for the Windows Remote Desktop client (`mstsc`), and later
the server, built on IronRDP. Priorities: resistance to disconnects, then
stability and speed. The client is portable. Windows (x64 and ARM64) is the
focus and is verified by hand; Linux is built and tested in CI and gets its
features after the Windows work; macOS comes later, built and tested only on
GitHub Actions. Hardware
targets NVIDIA, Intel and Snapdragon. The server is Windows-only. Stack and per-platform
decode: see "Platforms" in `docs/05-roadmap.md`.

## Where things are

- `docs/05-roadmap.md`: the eight plans and why we build on IronRDP. Read first.
- `docs/superpowers/plans/2026-12-09-resilient-client-core.md`: plan 1, task level.
- `README.md`: the short introduction; keep it short. `docs/reference.md`:
  prerequisites, build, run, flags, exit codes, manual host check.
- `docs/verification.md`: what has been run where, with results, and the
  hardware inventory of the machines tested.
- Background, only when needed: `docs/01-mstsc-reverse-engineering.md`,
  `docs/03-mstsc-gpu-pipeline.md` (plans 2 and 3), `docs/04-spec-digest.md`,
  `docs/02-rust-building-blocks-survey.md` (its "gaps" list is stale; the
  roadmap corrects it).

Crates under `crates/`:

| Crate | Role |
|---|---|
| `rmstsc-resilience` | Pure reconnect policy: backoff, retry-or-stop rules, budgets. Std only. |
| `rmstsc-session` | Supervisor, IronRDP adapter, end-to-end tests. |
| `rmstsc-chaos` | TCP fault-injection proxy for tests. |
| `rmstsc` | Headless command-line client with metrics. |
| `rmstsc-input` | winit keys and mouse to RDP input events. |
| `rmstsc-render` | wgpu renderer: the desktop texture, scaling and dimming in a shader. |
| `rmstsc-platform` | OS adapters, one module per OS plus fallbacks: saved passwords, clipboard, system keys, fonts, accent colour; for the server: screen capture, input injection, the account check, display power, the GPU encoder, sound capture, the server clipboard. The only crate that may contain `unsafe`. |
| `rmstsc-gui` | Windowed client: winit window, egui overlay (dialog, reconnect card, toolbar). |
| `rmstsc-server` | The server. As a Windows service (plan 6) it gives each logon a Windows session of its own through Windows' Remote Desktop service, with helper processes in the session for the screen, input, clipboard and sound; run directly (plan 5) it shares the session it runs in. OS-agnostic core on `ironrdp-server`, end-to-end tests with our client. |

## Verify

```
just check   # cargo check for x64 and ARM64, clippy -D warnings
just test    # unit and supervisor tests
just e2e     # end-to-end client and server tests (host architecture only)
```

## Rules

- A wrong password must never be retried; retries can lock the account.
- The password must never reach arguments, logs, metrics or debug output.
  The CLI (`rmstsc`) reads it only from `RMSTSC_PASSWORD`. The window
  (`rmstsc-gui`, plan 2) takes it from its dialog, holds it only in a
  `Secret`, and stores it only if the user ticks "Remember password", then
  only in Windows Credential Manager.
- The reconnect cookie stays inside IronRDP's memory. Never log or store it.
- No `unsafe` code (the workspace forbids it). One planned exception, decided
  2026-12-09: a single platform crate, with one module per OS, holds the code
  that cannot avoid it (hardware decode, sharing textures into wgpu,
  system-key capture; for the server, screen capture, input injection,
  encode and sound capture). Every unsafe block there carries a `// SAFETY:`
  comment and is covered by a test; all other crates keep
  `unsafe_code = "forbid"`.
- Keep platform-specific code behind `cfg(target_os)` in that platform crate
  (and the IronRDP adapter where IronRDP requires it); everything else must
  build and pass its tests on Windows and Linux (macOS later).
- The server's core (`rmstsc-server`) names no OS types: capture, input,
  account check, display power, encoder, clipboard and sound are interfaces,
  implemented in `rmstsc-platform` (the encoder in the fork's
  `ironrdp-egfx-native`). Only Windows is implemented.
- For a Windows session the service hands the user's plaintext password to Windows' Remote
  Desktop service, because the documented interface takes it that way. It is fetched once,
  wiped after use, and stays out of logs, arguments and files as before.
- The fork's `server/termsrv` (the protocol provider and the display driver, which run inside
  Windows' Remote Desktop service and a driver host) is a second place where `unsafe` is
  allowed. What we change or add there follows our rule: a `// SAFETY:` comment and a test.
- No general log-level option: the debug output of the authentication and
  connection crates is not audited for secrets. `--log-graphics` raises only
  `ironrdp_egfx` to debug.
- IronRDP comes from our fork `koderi-dp/Iron-rdp`, pinned to commit
  `41c10bfbea4a9cbaa1a6ef1319a2861177977dd1` (branch `rmstsc/tcp-stream-hook`:
  upstream `5f0c63d7db4e93ec759afaef003a968358e7eec2` plus our changes, since
  2026-12-10: the TCP stream hook, the disconnect code, per-frame timing
  in the graphics client, embedder-chosen graphics capability sets, and
  H.264 decode on a D3D11 device with pictures in shared textures, external composition of the graphics pipeline, and a UDP setup that runs
  alongside the connection, the server's bitmap scan width in bytes, which
  mstsc requires, a Media Foundation H.264 encoder that takes Direct3D 11 textures, auto-detect only for clients that support it, the bandwidth of a single write, the UDP side channel's state and round trip reported to the embedder, clipboards created on several threads at once, no file names in the clipboard's log lines, the UDP transport's traffic and retransmits reported to the embedder, and a hardened session protocol provider: no panic across COM, credentials fetched once and wiped, only a control pipe made with administrative rights is asked, a protocol version in its messages; and it names Windows' remote audio component, so its sessions have a sound device; and a hardened display driver: its structures asserted against the headers, no call to a function the framework lacks, its log off unless asked for and capped, no panic out of a callback, an ARM64 package; and for plan 7 a client session over a stream the embedder supplies, and the tag of the connection that logged on, and no UDP side channel offered on a connection the embedder marks). Never depend on a branch; moving the pin or the upstream base
  is a deliberate task. A change to IronRDP is made in a clone of the fork,
  tested there, pushed, and then pinned here. Keep each change small enough
  to propose upstream.
- One checkout, one branch per plan (decided 2026-12-15). Work in the main checkout, not in a
  git worktree, with one session at a time. A plan starts with `git switch -c <plan-branch>
  master`; its commits are pushed to that branch; it reaches `master` by one pull request at
  the end. Nothing is committed straight to `master`. Reasons: a worktree's long path broke a C
  dependency's build and every worktree grew its own build folder; `master` stays whole and CI
  runs once per plan.
- Do not weaken or delete tests to make them pass. Fix bugs with a failing
  test first.

## Easy to get wrong

- Building for ARM64 needs `clang-cl` on PATH, because the rustls crypto
  provider (`aws-lc-sys`) is built from C (`winget install LLVM.LLVM`, then
  add `C:\Program Files\LLVM\bin` to PATH). `just check` fails early without it.
- `just check` needs both `x86_64-pc-windows-msvc` and
  `aarch64-pc-windows-msvc` added to the pinned toolchain (1.100.1). The pin
  is ours, not IronRDP's minimum: IronRDP's repo pins 1.94.1, and it builds and
  passes all tests on 1.100.1 (checked 2026-12-10).
- Where WSL is installed, `bash` on PATH is WSL's Linux shell. The justfile
  therefore names `C:/Program Files/Git/bin/bash.exe` on Windows; with Git
  elsewhere, use `just --shell <bash.exe> --shell-arg -cu <recipe>`.
- The TLS backend is IronRDP's `rustls` feature with aws-lc-rs. The test
  server and the client must use the same provider; enabling `ring` as well
  makes rustls panic on an ambiguous default provider.
- Trust roots for strict validation come from the current user's Windows
  `Root` store through `rustls-native-certs`. `--cert-sha256` is an exception
  to strict validation, not a restriction: IronRDP consults it only after
  strict validation fails.
- Linux in WSL: work in a clone on the Linux filesystem
  (`git clone /mnt/c/<path-to-repo> ~/src/rust-mstsc`, then `git pull`), not
  under `/mnt/c`: the Windows checkout has CRLF line endings and its
  `target/` holds Windows builds. WSL's PATH also contains the Windows
  `cargo.exe`; put `~/.cargo/bin` first. The justfile needs `just` 1.59 or
  newer (`cargo install just --locked`); Ubuntu's packaged 1.21 cannot parse
  it. WSLg has no GPU acceleration on the Snapdragon laptop (`llvmpipe`).
- The window must not register for raw keyboard input: `rmstsc-gui` calls
  `listen_device_events(DeviceEvents::Never)`. With winit's default, Windows
  does not call the system-key hook reliably while our window is in front.
- Build output goes to the checkout's own `target`. One exception: in a worktree with a long
  path, a C dependency's build can fail on Windows' path limit (seen in plan 6: `libopus_sys`,
  CMake's FileTracker, `FTK1011`, building the fork in a worktree). Only then set
  `CARGO_TARGET_DIR` to `C:/rt/<worktree name>`, say so in the report, and delete that folder
  when the work is merged. No other folder outside the checkout, and no extra clone or worktree
  for a build (earlier sessions left `C:\t6`, `C:\t7`, `C:\t8`, `C:\t8b` and `C:\src`,
  166 GB). Cargo never removes old output: `just sweep` deletes what was not used for three
  days in this checkout, its worktrees, the fork's clones and `C:/rt` (needs
  `cargo install cargo-sweep`).
- A test or script that presses keys system-wide (`SendInput`, `keybd_event`)
  reaches whatever window is in front. Never send Escape that way.
- IronRDP's `RdpClient::run()` is not `Send`. The adapter runs it on its own
  thread with a single-threaded runtime. The server's `Server` is not `Send`
  either (current-thread runtime).
- `rmstsc-server` must run in the user's interactive desktop session; from
  SSH (session 0) Direct3D 11 and the encoder work but screen capture does
  not. On `nuck10` (no keyboard) the session is moved to the console with
  `tscon` and the server started there by a scheduled task
  (`docs/reference.md`).
- Windows refuses Desktop Duplication with access denied both while the
  display is asleep and while a secure desktop (lock screen, UAC) is in
  front. `SendInput` fails with "Access is denied" while a lock screen,
  screen saver or UAC prompt takes the input: the injection test then
  prints SKIPPED (only then; with the session's own desktop in front a
  refusal fails it), the wake test passes without a word.
- mstsc takes AVC420, so it gets H.264 from our server; the bitmap path is
  exercised with mstsc only with the server's `--no-h264`.

## Known limits (plan 4 is working on these)

- A silently dead link: the session socket now has TCP keepalive (probe after
  5 s idle, dropped after 5 unanswered probes) and a 15 s bound on
  unacknowledged data (`LIVENESS` in `ironrdp_engine.rs`), so the OS should
  end the connection within about 15 s. The settings are verified to be on
  the socket; the time to notice a really dead link is not yet measured by
  hand. It cannot be tested through `rmstsc-chaos`: the proxy's own kernel
  answers keepalive probes and acknowledges data. `--silence-timeout` stays
  off by default (IronRDP has no probe a server must answer).
- A drop shorter than those limits with an unchanged address does not break
  TCP, so it causes no reconnect; see `docs/verification.md`.
- After a long drop, the next attempt now starts when the route to the server
  returns (`network.rs`) instead of waiting out the backoff, which cost
  16.8 s on the real host. Not yet measured by hand.
- UDP is on by default (`--no-udp` turns it off) and is set up alongside the
  connection, so an unanswered offer no longer delays connecting. Version 2
  is offered: the only one the test host answers. With UDP up, the info
  panel's traffic rows describe only the TCP connection; the round trip has
  a row per transport (the UDP transport's own estimate, and TCP's lowest
  and smoothed values from the OS).

## State and next

Plan 1 (nine tasks, two review fix passes) is merged into `master`
(2026-12-09). It is verified on x64, on native ARM64, and against a real
Windows host, including a 75 s Wi-Fi drop with one reconnect
(`docs/verification.md`). Each new plan gets its own branch from `master` (see "Rules").

Plan 2 (windowed client, `docs/superpowers/plans/2026-12-09-windowed-client.md`)
is merged into `master` (2026-12-10) and verified on Windows ARM64
(`docs/verification.md`). Still to check by hand:
audio playback, AltGr typing, no stuck Alt after switching away. File copy
both ways (against Windows' host and our server) and an image from remote to
local were verified on 2026-12-12 (`docs/verification.md`).

Plan 4 (transport resilience,
`docs/superpowers/plans/2026-12-10-transport-resilience.md`) is merged into
`master` (2026-12-10). Still to check by
hand: reconnect time after a 75 s Wi-Fi drop, time to notice a network cut on
the server side (idle and while typing), the NETWORK rows of the info panel.
Left open on purpose: no "TCP + UDP" indicator, connect timeouts unchanged.
UDP became the default on 2026-12-11 (plan 3).

Plan 3 (hardware decode,
`docs/superpowers/plans/2026-12-10-hardware-decode.md`) is merged into
`master` (2026-12-11) and verified on Windows ARM64 (`docs/verification.md`).
The window needs no options: it asks about an untrusted certificate, uses
UDP, asks for H.264, composes on the GPU and decodes on the GPU where
DirectX 12 allows, each with a fallback (`crates/rmstsc-gui/src/path.rs`);
`--no-udp`, `--no-h264`, `--no-gpu-compose` and `--no-gpu-decode` turn
pieces off. Put off on purpose (the user, 2026-12-11): H.264 decode on the
CPU slowed 5 to 8 times once while on battery (cause not confirmed), one
6 s stall with GPU decode over UDP, a real driver reset during a session,
the Adreno decoder's wrong output on one synthetic stream, GPU decode on
NVIDIA, Intel and AMD. The performance goal stays 60 frames per second with
GPU decode and a 3 to 5 ms round trip against the test host (`nuck10`, a
physical x64 machine with Intel Iris Xe that runs Windows' own RDP host).

Plan 5 (standalone server,
`docs/superpowers/plans/2026-12-11-standalone-server.md`) is merged into
`master` (2026-12-12). The server runs on `nuck10` in the console session of
the account `test`, the client on the laptop. Verified by hand
(`docs/verification.md`): our client and mstsc see the real screen, input,
start with the display asleep, 60 frames per second with H.264 from Intel
Quick Sync over UDP (scrolling text and a full screen of moving text), the
pointer during window drags, the info panel's rows, sound playback, clipboard
text, images and files both ways, a resolution change. Still to check by
hand: sound delay and device switch, network drops of 10 s and 75 s, a killed
client, rotation, the missing UDP firewall rule, lock screen and UAC, more
than one monitor, mstsc with H.264, `--no-gpu-encode`, rate control on a
congested link. Open: AVC444 (coloured thin text), no bandwidth figure for
rate control while graphics go over UDP, a Linux implementation.

Plan 6 (server on real Windows sessions,
`docs/superpowers/plans/2026-12-13-windows-sessions.md`) is done on its branch (2026-12-15).
`rmstsc-server install` registers a service, a listener of Windows' Remote Desktop service
(`RMSTSC-Tcp`, port 3391), IronRDP's protocol provider and its display driver; `uninstall`
removes exactly those, `recover` only the listener. Each logon becomes a Windows session of
its own; a logon of an account that has a session, at the console too, takes that session
over and the console goes to the sign-in screen. Verified on `nuck10` with our client
(`docs/verification.md`): install and uninstall against a snapshot, the picture (H.264 from
the GPU, UDP), sound heard, clipboard text, image and file both ways, the lifecycle (leave,
drop, grace period, takeover, logoff with its reason shown by the client), the pause of
clipboard and sound while the session is locked. The driver is signed with our own
certificate, which `install --trust-driver-certificate` trusts on the machine; `just
windows-sessions-package` builds the folder to install. Still to check by hand: a session
started at a physical keyboard taken over, the monitor during a takeover, unlocking through
the client and sharing resuming in the same connection, a UAC prompt, Ctrl+Alt+End, sound
delay, a real paste in Explorer, mstsc as the client, and plan 5's list above. Limits: a
session Windows' own Remote Desktop has joined cannot be joined through ours, and the other
way round, until it is logged off; a client closed while unread data is in its socket may be
taken for a dropped link (the session then waits out the 60 s grace period). Later: an Inno
Setup installer, a signature for other people's machines, proposing the fork's changes
upstream.
