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

## Second fix pass (done)

- The silence watchdog is now opt-in (`--silence-timeout <seconds>`, default
  off). IronRDP at the pinned commit offers no client-initiated probe a server
  must answer, so a fixed timeout cannot tell a dead link from a static
  desktop. With it off, a silently dead link is noticed only when TCP gives
  up, which can take minutes. Plan 4 must solve this properly (own the
  socket for TCP keepalive, or add a probe upstream).
- Certificate pinning exists: `--cert-sha256` (see `README.md`). It is an
  exception to strict validation, not a restriction, because IronRDP calls the
  callback only after strict validation fails. Every rejected leaf's
  fingerprint is logged at warn level.
- Transient server disconnects (crashes, out of memory, shutdown, reboot,
  protocol errors) are retried; logoff, admin disconnect, replaced
  connection, timeouts, licensing and policy denials are final.
- Logon-error events are unit-tested through a pure mapping function.
- The password is zeroed on drop; it is not removed from the process
  environment (that needs `unsafe`, which is forbidden).

## ARM64 verification (done 2026-12-09)

Run natively on a Snapdragon X2 Elite Extreme (X2E94100) laptop, Windows 11
ARM64, toolchain `1.94.1-aarch64-pc-windows-msvc`, clang-cl 23.1.7 (winget
`LLVM.LLVM`, native ARM64 build), MSVC from Visual Studio 2026 Community.

| Command | Result |
|---|---|
| `just check` (x64 and ARM64 check, clippy `-D warnings`) | pass |
| `just test` | pass, 70 tests |
| `just e2e` | pass, 12 of 12, about 40 s; run three times, no flakes |
| `cargo build --release -p rmstsc` | pass; PE machine `0xAA64` (native ARM64, not ARM64EC or x64) |

No code changes were needed: nothing failed on ARM64. Fixed in docs: the
README's scoop path held literal BEL and backspace bytes where `\apps` and
`\bin` belonged; the README now names the x64 target and winget LLVM. The
justfile now calls Git Bash by full path on Windows (see the WSL `bash` trap
below).

Machine notes for plans 2, 3 and 8 (reported, not used by code yet):

- GPU: Qualcomm Adreno X2-90, driver 32.0.181.0 (2026-06-10), WDDM 3.2,
  D3D feature level 12_2. Hardware-accelerated GPU scheduling is supported
  but off.
- DXVA decode modes reported by dxdiag: H.264 (`DXVA2_ModeH264_VLD_NoFGT`),
  HEVC Main and Main10, VP9 profile 0 and 10-bit profile 2, AV1 profile 0.
- Media Foundation decoders registered under `HKCR\MediaFoundation\Transforms`
  are Microsoft's software-registered MFTs only, including the Microsoft H.264
  decoder, which uses DXVA when given a D3D device manager. No vendor hardware
  decoder MFT appears there. Codec packages: HEVC Video Extension 2.5.48
  (ARM64) and VP9 Video Extensions are installed; the AV1 Video Extension is
  not.
- `MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL |
  SORTANDFILTER)`, run once from a throwaway PowerShell script (not in the
  repo), returns no hardware MFT for any codec. H.264: Microsoft H264 Video
  Decoder MFT. HEVC: HEVCVideoExtension. VP9: VP9VideoExtensionDecoder. AV1:
  none. All are flagged synchronous software MFTs. So on this Snapdragon,
  GPU decode is reachable only by giving the Microsoft decoders a D3D11
  device manager (DXVA); plan 3 must not look for a vendor MFT, and AV1 needs
  the Store's AV1 Video Extension.

## Real-host check (2026-12-09, partly done)

Host: a Windows test VM on the LAN, reached over the laptop's Wi-Fi (its only
active adapter). NLA (`HYBRID_EX`), self-signed certificate.

- First connect without `--cert-sha256` stopped with exit 3 before any
  credential was sent and logged the leaf's SHA-256, as designed.
- With the logged fingerprint pinned, a 10 s session connected in 178 ms and
  closed cleanly (exit 0). The password did not appear in logs or metrics.
- Wi-Fi drop: a 90 s session with Wi-Fi off from 20:42:53 to 20:43:04 UTC
  (about 11 s, by the WLAN and NetworkProfile event logs; same DHCP address
  afterwards). Result: **no reconnect**, `outages_ms` empty, exit 0, and the
  server acknowledged the close 20 ms after `--duration` expired, so the TCP
  connection survived the outage. This is TCP retransmission riding through a
  short drop while the address stays the same, not a client fault, but it
  means the README's manual check does not exercise the reconnect path with a
  5 s drop. To force it, the outage must outlast TCP's retransmission timeout
  (try 60 to 90 s), or the connection must be reset (address change, or a
  server-side kill).

## Not done, needs a person or hardware

- The real-host reconnect path is still unproven; see above.

## Things that are easy to get wrong

- IronRDP is pinned to commit `5f0c63d7db4e93ec759afaef003a968358e7eec2`.
  Never depend on a branch. Its source is in cargo's git checkout cache.
- The TLS backend is IronRDP's `rustls` feature (aws-lc-rs). Building for ARM64
  needs `clang-cl` on PATH (`winget install LLVM.LLVM` or `scoop install
  llvm`); `just check` fails early without it.
- Where WSL is installed, `bash` on PATH is `C:\Windows\system32\bash.exe`,
  the Linux shell, which cannot use the Windows toolchain. The justfile
  therefore names `C:/Program Files/Git/bin/bash.exe` on Windows; with Git
  elsewhere, use `just --shell <bash.exe> --shell-arg -cu <recipe>`.
- `just check` needs both `x86_64-pc-windows-msvc` and
  `aarch64-pc-windows-msvc` added to the pinned toolchain. Trust roots for strict validation: the current user's Windows
  `Root` store, through `rustls-native-certs`.
- The test server and the client must use the same rustls crypto provider
  (aws-lc-rs). Enabling `ring` as well makes rustls panic on an ambiguous
  default provider.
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

1. Run the real-host check from `README.md`.
2. Merge `feat/resilient-client-core` into `master`.
3. Write the task-level plan for plan 2 (windowed client with GPU
   presentation). Plans 4 and 5 do not depend on plan 2 and can run in
   parallel with it.
