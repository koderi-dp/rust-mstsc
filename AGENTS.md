# rust-mstsc

Start with [development](docs/DEVELOPMENT.md), [roadmap](docs/ROADMAP.md)
and [verification](docs/TESTING.md). Read the relevant crate and existing
tests before changing behavior. Keep the README short.

## Work tracking

GitHub Issues own scope, priority, dependencies and acceptance criteria.
Use milestones for plan progress and pull requests for implementation history.
Check the current branch, working tree, open PRs, CI and issue dependencies
before selecting the highest-priority unblocked work. Follow the user's
selected task when specified. Start a focused branch from current master.

Link the issue in the PR. Use automatic closure only if merging satisfies
all acceptance criteria. Leave hardware verification open until evidence
exists. Record test scope, revision, limitations and any follow-up issues.
Update technical docs with changes and the roadmap when direction changes.
Keep implementation checklists in GitHub and avoid parallel planning folders.

Use one checkout and one active branch at a time. Keep build artifacts in
its target directory. Only use a temporary short path for FTK1011, record it
and clean it up after merge. Keep commits focused and go through a PR.
Merge current master into the branch before opening the PR and again before
merging it if master moved: CI tests a change once, on the PR, and master
only rebuilds the cache.

## Engineering rules

- Select QUIC or TCP before authentication. One attempt means one logon.
  Paused sessions never log on. Configure quinn with explicit aws-lc-rs
  and early data disabled.

- A wrong password must never be retried; retries can lock the account.
- The password must never reach arguments, logs, metrics or debug output.
  The CLI (`rmstsc`) reads it only from `RMSTSC_PASSWORD`. The window
  (`rmstsc-gui`, plan 2) takes it from its dialog, holds it only in a
  `Secret`, and stores it only if the user ticks "Remember password", then
  only in Windows Credential Manager.
- The reconnect cookie stays inside IronRDP's memory. Never log or store it.
- The workspace forbids `unsafe` except in `rmstsc-platform`, which, with one module per OS, holds the code
  that cannot avoid it (hardware decode, sharing textures into wgpu,
  system-key capture, for the server, screen capture, input injection,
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

- Use the pinned [IronRDP fork](docs/IRONRDP.md). Change and test the fork
  separately before updating the commit and lockfile here.
- Keep system keys remote only while focused and fullscreen. Never send
  Escape system-wide from a test. Preserve strict certificate checks.
- Add a failing regression test before fixing bugs. Never weaken a test to
  obtain a pass. Run applicable checks from [testing](docs/TESTING.md).
  Report skipped hardware checks separately.
- Keep privileged service, driver, signing and release operations separate
  from ordinary verification. Use an authorized lab with recovery prepared.
