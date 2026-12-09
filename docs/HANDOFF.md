# Handoff: how to continue this project in a new session

Last updated 2026-12-09.

## What this project is

A Rust replacement for the Windows Remote Desktop client (`mstsc`), and later
the server, built on the open-source IronRDP engine. The goals are stability,
speed, and above all resistance to disconnects. Target hardware: NVIDIA, Intel
and Snapdragon ARM, on Windows x64 and ARM64.

## Read these first, in order

1. `docs/05-roadmap.md` — the eight plans and why we build on IronRDP.
2. `docs/superpowers/plans/2026-12-09-resilient-client-core.md` — plan 1, task level.
3. `README.md` — build, run, flags, exit codes.
4. Background, only when needed:
   - `docs/01-mstsc-reverse-engineering.md` — how mstsc works.
   - `docs/03-mstsc-gpu-pipeline.md` — its GPU decode and shader pipeline (needed for plans 2 and 3).
   - `docs/04-spec-digest.md` — Microsoft RDP spec notes (reconnect, UDP, graphics).
   - `docs/02-rust-building-blocks-survey.md` — crate survey. Its "gaps" list is
     stale; the roadmap corrects it.

## State

Branch `feat/resilient-client-core` holds plan 1, all nine tasks, plus one fix
pass after a whole-branch review. `master` holds only the docs. Nothing is
merged yet.

Four crates under `crates/`:

| Crate | Role |
|---|---|
| `rmstsc-resilience` | Pure reconnect policy: backoff, retry-or-stop rules, budgets. Std only. |
| `rmstsc-session` | Supervisor, IronRDP adapter, end-to-end tests. |
| `rmstsc-chaos` | TCP fault-injection proxy for tests. |
| `rmstsc` | Headless command-line client with metrics. |

Verify with `just check`, `just test`, `just e2e`.

## In progress when this was written

A second fix pass was running. Check `git log` for these; anything missing is
still to do:

1. Idle-session false reconnects: the 20-second silence watchdog in
   `crates/rmstsc-session/src/ironrdp_engine.rs` would reconnect a session
   whose desktop is static. To be replaced by a probe the server answers, or
   made opt-in.
2. Certificate pinning (`--cert-sha256`) so self-signed hosts do not need
   `--insecure-accept-any-certificate`.
3. Unit tests that feed a real logon-error event through the adapter.
4. Retrying transient server-initiated disconnects, if IronRDP exposes the
   server's error code.
5. Wiping the password from memory; realistic client identity values.

## Not done, needs a person or hardware

- No run against a real Windows host yet. The manual check is in `README.md`.
- ARM64 is compile-checked only. The end-to-end tests are x64-only because the
  test server's crypto dependencies need `clang-cl` on ARM64.
- Nothing has run on Snapdragon hardware.

## Things that are easy to get wrong

- IronRDP is pinned to commit `5f0c63d7db4e93ec759afaef003a968358e7eec2`.
  Never depend on a branch. Its source is in cargo's git checkout cache.
- Use IronRDP's `native-tls` feature. `rustls` does not build for ARM64 on a
  machine without `clang-cl`.
- The toolchain is pinned to 1.94.1. The ARM64 target must be added for that
  toolchain: `rustup target add aarch64-pc-windows-msvc` inside the project.
- IronRDP's `RdpClient::run()` is not `Send`. The adapter runs it on its own
  thread with a single-threaded runtime.
- A wrong password must never be retried; retries can lock the account.
- The password comes only from the `RMSTSC_PASSWORD` environment variable and
  must never reach arguments, logs, metrics or debug output.
- The reconnect cookie stays inside IronRDP's memory. Never log or store it.

## How the work was run

Subagents implemented the tasks (Sonnet, Haiku for small ones), with no review
between tasks, then one Opus review of the whole branch and one fix pass with
a failing test first for each finding.

## Next

1. Finish and verify the second fix pass; run the real-host check.
2. Merge `feat/resilient-client-core` into `master`.
3. Write the task-level plan for plan 2 (windowed client with GPU
   presentation). Plans 4 and 5 do not depend on plan 2 and can run in
   parallel with it.
