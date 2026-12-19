# Development handoff

Read [AGENTS.md](../AGENTS.md), the [roadmap](ROADMAP.md) and
[architecture](ARCHITECTURE.md). Use the [reference](reference.md) for
prerequisites, client flags, service setup and recovery. Check live work first.

```sh
git status -sb
git fetch origin
git log -5 --oneline origin/master
gh pr list
gh run list --limit 8
gh issue list --label priority:high --search "-label:blocked"
```

Use [milestones](https://github.com/koderi-dp/rust-mstsc/milestones) to select
scope. Search for duplicates before creating an issue. Include the objective,
acceptance checks, platform, verification method and blocking issues. Assign
one priority and a relevant component. Use native dependencies and remove
`blocked` when prerequisites clear.

Follow Backlog → Ready → In Progress → In Review → Verification → Done.
Untriaged open issues start in Backlog. Use `ready`, `in-progress`, `in-review`
or `needs-verification` to filter open work when a board is unavailable.
Close only with acceptance evidence. Keep issue status out of Markdown.

### Live issue views

[Backlog](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aopen+-label%3Aready+-label%3Ain-progress+-label%3Ain-review+-label%3Aneeds-verification) ·
[Ready](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aopen+label%3Aready+-label%3Ablocked) ·
[In progress](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aopen+label%3Ain-progress) ·
[Review](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aopen+label%3Ain-review) ·
[Verification](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aopen+label%3Aneeds-verification) ·
[Done](https://github.com/koderi-dp/rust-mstsc/issues?q=is%3Aissue+is%3Aclosed+reason%3Acompleted)

## Resuming work

At the migration baseline (`2d7af99`), Plans 1–6 had landed. The
[QUIC PR](https://github.com/koderi-dp/rust-mstsc/pull/12) has additional
code and hand checks. Check its current head and CI before working on
transport. When reconciling its docs, retain new technical findings and
hardware results, migrate open tasks to issues and keep the shared agent
entry point. See [Plan 7 review](https://github.com/koderi-dp/rust-mstsc/issues/16).

Run [targeted checks](TESTING.md), review [fork constraints](IRONRDP.md),
and use [benchmark procedures](BENCHMARKS.md) for performance changes.
Record reproducible evidence in [verification](verification.md).

## Build and runtime pitfalls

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
- A test or script that presses keys system-wide (`SendInput`, `keybd_event`)
  reaches whatever window is in front. Never send Escape that way.
- IronRDP's `RdpClient::run()` is not `Send`. The adapter runs it on its own
  thread with a single-threaded runtime. The server's `Server` is not `Send`
  either (current-thread runtime).
- `rmstsc-server` must run in the user's interactive desktop session; from
  SSH (session 0) Direct3D 11 and the encoder work but screen capture does
  not. On `nuck10` (no keyboard) the session is moved to the console with
  `tscon` and the server started there by a scheduled task
  (`reference.md`).
- Windows refuses Desktop Duplication with access denied both while the
  display is asleep and while a secure desktop (lock screen, UAC) is in
  front. `SendInput` fails with "Access is denied" while a lock screen,
  screen saver or UAC prompt takes the input: the injection test then
  prints SKIPPED (only then; with the session's own desktop in front a
  refusal fails it), the wake test passes without a word.
- mstsc takes AVC420, so it gets H.264 from our server; the bitmap path is
  exercised with mstsc only with the server's `--no-h264`.

## Connection diagnostics

- A silently dead link: the session socket now has TCP keepalive (probe after
  5 s idle, dropped after 5 unanswered probes) and a 15 s bound on
  unacknowledged data (`LIVENESS` in `ironrdp_engine.rs`), so the OS should
  end the connection within about 15 s. The settings are verified to be on
  the socket; the time to notice a really dead link is not yet measured by
  hand. It cannot be tested through `rmstsc-chaos`: the proxy's own kernel
  answers keepalive probes and acknowledges data. `--silence-timeout` stays
  off by default (IronRDP has no probe a server must answer).
- A drop shorter than those limits with an unchanged address does not break
  TCP, so it causes no reconnect; see `verification.md`.
- After a long drop, the next attempt now starts when the route to the server
  returns (`network.rs`) instead of waiting out the backoff, which cost
  16.8 s on the real host. Not yet measured by hand.
- UDP is on by default (`--no-udp` turns it off) and is set up alongside the
  connection, so an unanswered offer no longer delays connecting. Version 2
  is offered: the only one the test host answers. With UDP up, the info
  panel's traffic rows describe only the TCP connection; the round trip has
  a row per transport (the UDP transport's own estimate, and TCP's lowest
  and smoothed values from the OS).

## Populate the GitHub board

The [repository Projects page](https://github.com/koderi-dp/rust-mstsc/projects)
links the board. The optional [setup helper](../tools/setup_project.py) uses
Python 3 and GitHub CLI. Preview open milestone issues from the root with
`python tools/setup_project.py`. For setup, sign in to GitHub CLI as the
repository owner with Projects write access. For a standard OAuth login,
`gh auth refresh -h github.com -s project` adds that scope.

Run `python tools/setup_project.py --apply` and check the title and URL
before confirming. The helper requires exactly one linked project, configures
the six status columns on an empty default project, adds a board view when
needed and imports open milestone issues. It preserves populated statuses.
Do not reset a populated board to run this helper. Add missing status options
manually on a customized project. This is a one-time import, not a sync job.
Use the project for daily moves and update issue labels for filtered views.
