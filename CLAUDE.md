# rust-mstsc

A Rust replacement for the Windows Remote Desktop client (`mstsc`), and its server, built on
IronRDP. Priorities: resistance to disconnects, then stability and speed. Windows (x64 and
ARM64) is the focus and is verified by hand; Linux is built and tested in CI and gets features
after Windows; macOS comes later, on GitHub Actions only. Hardware targets NVIDIA, Intel and
Snapdragon. The server is Windows-only. Stack and decode per platform: "Platforms" in
`docs/roadmap.md`.

## Where things are

- `docs/README.md`: the index of every document. Read `docs/roadmap.md` first, then
  `docs/status.md`; a plan's tasks are in `docs/plans/NN-<name>.md`.
- `README.md`: the short introduction; keep it short.
- Crate-specific pitfalls: `crates/rmstsc-server/CLAUDE.md`, `crates/rmstsc-gui/CLAUDE.md`.

| Crate | Role |
|---|---|
| `rmstsc-resilience` | Pure reconnect policy: backoff, retry-or-stop rules, budgets. Std only. |
| `rmstsc-session` | Supervisor, IronRDP adapter, end-to-end tests. |
| `rmstsc-chaos` | TCP and UDP fault-injection proxy for tests. |
| `rmstsc-wire` | The protocol beside RDP inside QUIC: messages, limits, version. Std and `bytes`, no I/O. |
| `rmstsc` | Headless command-line client with metrics. |
| `rmstsc-input` | winit keys and mouse to RDP input events. |
| `rmstsc-render` | wgpu renderer: the desktop texture, scaling and dimming in a shader. |
| `rmstsc-platform` | OS adapters, one module per OS plus fallbacks (client: saved passwords, clipboard, system keys, fonts, accent colour; server: capture, input injection, account check, display power, GPU encoder, sound capture, clipboard). The only crate that may contain `unsafe`. |
| `rmstsc-gui` | Windowed client: winit window, egui overlay (dialog, reconnect card, toolbar). |
| `rmstsc-server` | The server, OS-agnostic core on `ironrdp-server`. Run directly it shares its session; as a Windows service it gives each logon its own Windows session through Windows' Remote Desktop service, with helper processes in the session. |

## Verify

```
just check   # cargo check for x64 and ARM64, clippy -D warnings
just test    # unit and supervisor tests
just e2e     # end-to-end client and server tests (host architecture only)
```

## Rules

- A wrong password must never be retried; retries can lock the account.
- A paused connection never logs on. The client chooses between QUIC and TCP before the logon, so
  one attempt is one logon.
- The password never reaches arguments, logs, metrics or debug output. The CLI reads it only
  from `RMSTSC_PASSWORD`. The window holds it only in a `Secret` and stores it only when
  "Remember password" is ticked, then only in Windows Credential Manager. The service hands it
  in plaintext to Windows' Remote Desktop service (the documented interface takes it so):
  fetched once, wiped after use.
- The reconnect cookie stays inside IronRDP's memory. Never log or store it.
- No `unsafe` (the workspace forbids it), with two exceptions: `rmstsc-platform`, and the
  fork's `server/termsrv` (protocol provider, display driver). Every unsafe block there has a
  `// SAFETY:` comment and a test.
- Platform-specific code only behind `cfg(target_os)` in `rmstsc-platform` (and the IronRDP
  adapter where IronRDP requires it); everything else builds and passes its tests on Windows
  and Linux.
- `rmstsc-server` names no OS types: capture, input, account check, display power, encoder,
  clipboard and sound are interfaces implemented in `rmstsc-platform` (the encoder in the
  fork's `ironrdp-egfx-native`).
- No general log-level option: the debug output of the authentication and connection crates
  is not audited for secrets. `--log-graphics` raises only `ironrdp_egfx` to debug.
- IronRDP comes from our fork `koderi-dp/Iron-rdp`, pinned to commit
  `41c10bfbea4a9cbaa1a6ef1319a2861177977dd1` (branch `rmstsc/tcp-stream-hook`; what it adds:
  `docs/ironrdp-fork.md`). Never depend on a branch; moving the pin or the upstream base is a
  deliberate task. A change is made in the clone `C:\source\projects\Iron-rdp`, tested there,
  pushed to that branch, then pinned here, and listed in `docs/ironrdp-fork.md`. Keep each
  change small enough to propose upstream.
- One checkout, one branch per plan: work in the main checkout, not a git worktree, one session
  at a time. A plan starts with `git switch -c <plan-branch> master`, pushes to that branch and
  reaches `master` by one pull request. Nothing is committed straight to `master`.
- Do not weaken or delete tests to make them pass. Fix bugs with a failing test first.

## Easy to get wrong

- Building for ARM64 needs `clang-cl` on PATH (`aws-lc-sys` is built from C): `winget install
  LLVM.LLVM`, then add `C:\Program Files\LLVM\bin` to PATH. `just check` fails early without it.
- `just check` needs `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc` added to the pinned
  toolchain (1.100.1, ours; IronRDP pins 1.94.1 and passes on 1.100.1).
- Where WSL is installed, `bash` on PATH is WSL's. The justfile names
  `C:/Program Files/Git/bin/bash.exe`; with Git elsewhere use
  `just --shell <bash.exe> --shell-arg -cu <recipe>`.
- TLS is IronRDP's `rustls` feature with aws-lc-rs on both ends; enabling `ring` as well makes
  rustls panic on an ambiguous default provider. `quinn`'s TLS configurations are built by
  hand with the provider named, never with its convenience constructors.
- Trust roots come from the current user's Windows `Root` store (`rustls-native-certs`).
  `--cert-sha256` is consulted only after strict validation fails: an exception, not a
  restriction.
- Linux in WSL: work in a clone on the Linux filesystem (`git clone /mnt/c/<repo>
  ~/src/rust-mstsc`), not under `/mnt/c` (CRLF, Windows `target/`). Put `~/.cargo/bin` before
  WSL's copy of the Windows `cargo.exe`. The justfile needs `just` 1.59 or newer.
- Build output only in the checkout's own `target`: no other folder, clone or worktree for a
  build (old ones once took 166 GB). Only where a long path breaks a C dependency's build
  (`FTK1011`) set `CARGO_TARGET_DIR=C:/rt/<name>`, say so, and delete it after the merge.
  `just sweep` removes output unused for three days (needs `cargo install cargo-sweep`).
- A test or script that presses keys system-wide (`SendInput`, `keybd_event`) reaches whatever
  window is in front. Never send Escape that way.
- IronRDP's `RdpClient::run()` is not `Send`; the adapter runs it on its own thread with a
  single-threaded runtime.
