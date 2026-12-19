# Documents

Naming: a plan is `plans/NN-<name>.md`, by its number (the date is in its header). Living
documents, kept up to date as the work goes on, have plain names. Background written once is in
`research/`.

## Read first

| Document | What it is |
|---|---|
| `roadmap.md` | The plans, their order and why we build on IronRDP |
| `status.md` | Where each plan stands, the hand checks still to do, the known limits |

## Living documents

| Document | What it is |
|---|---|
| `reference.md` | Prerequisites, build, run, flags, exit codes, the test host `nuck10` |
| `verification.md` | What was run where, with results; the hardware inventory |
| `ironrdp-fork.md` | What our IronRDP fork adds, commit by commit |
| `hand-checks/plan7.md` | Plan 7's hand checks on `nuck10`: who does what, in order (scripts in `scripts/nuck10/`) |

## Plans (task level)

| Plan | Document |
|---|---|
| 1 | `plans/01-resilient-client-core.md`: headless client that survives drops |
| 2 | `plans/02-windowed-client.md`: the window, input, clipboard, sound |
| 3 | `plans/03-hardware-decode.md`: H.264 decode and composition on the GPU |
| 4 | `plans/04-transport-resilience.md`: keepalive, liveness, UDP side channel |
| 5 | `plans/05-standalone-server.md`: the server in the session it runs in |
| 6 | `plans/06-windows-sessions.md`: the server as a service, a Windows session per logon |
| 7 | `plans/07-own-transport.md`: the session inside QUIC between our client and server |
| 9 | `plans/09-gnome-server.md`: the server on Linux with GNOME (draft) |

## Research (background, only when needed)

| Document | What it is |
|---|---|
| `research/mstsc-reverse-engineering.md` | How mstsc behaves, from its binaries |
| `research/mstsc-gpu-pipeline.md` | mstsc's decode and display pipeline (plans 2 and 3) |
| `research/rdp-spec-digest.md` | The parts of the RDP specifications we rely on |
| `research/rust-building-blocks-survey.md` | The Rust crates considered (its "gaps" list is stale; the roadmap corrects it) |
