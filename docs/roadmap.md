# Product roadmap

Preserve sessions through link loss, protect credentials and keep ordinary
RDP interoperable. Windows x64 and ARM64 are the primary platforms. Establish
comparable measurements before changing transport defaults.

[Issues](https://github.com/koderi-dp/rust-mstsc/issues) contain actionable work
and acceptance criteria. [Milestones](https://github.com/koderi-dp/rust-mstsc/milestones)
track remaining work from the migration onward. Historical implementations
are documented in the [verification log](verification.md). Milestone percentages
measure tracked follow-ups only.

| Plan | Direction | Evidence needed |
| --- | --- | --- |
| 1 · Resilient core | Preserve the shipped retry and credential rules | Keep [supervisor and reconnect checks](testing.md) passing |
| [2 · Client](https://github.com/koderi-dp/rust-mstsc/milestone/2) | Focus, display and desktop integration | Real keyboard, mixed DPI and OS-specific checks |
| [3 · Graphics](https://github.com/koderi-dp/rust-mstsc/milestone/3) | Keep frames on the GPU with a dependable fallback | Compare pixels, frame times and device loss on physical adapters |
| [4 · Resilience](https://github.com/koderi-dp/rust-mstsc/milestone/4) | Detect outages and recover promptly | Measure real link loss separately from proxy faults |
| [5 · Standalone server](https://github.com/koderi-dp/rust-mstsc/milestone/5) | Share the interactive desktop | Qualify both native and mstsc clients |
| [6 · Windows sessions](https://github.com/koderi-dp/rust-mstsc/milestone/1) | Isolate logons, reconnects and session handovers | Verify monitor privacy, lifecycle and rollback |
| [7 · QUIC](https://github.com/koderi-dp/rust-mstsc/milestone/6) | Evaluate an optional transport between our endpoints | Validate migration, blocked UDP fallback and visual quality under loss |
| [8 · Performance](https://github.com/koderi-dp/rust-mstsc/milestone/7) | Compare against mstsc and Moonlight | Publish [reproducible measurements](benchmarks.md) |
| [9 · GNOME](https://github.com/koderi-dp/rust-mstsc/milestone/8) | After Plan 7, evaluate the [Linux server design](gnome.md) | Pass takeover, seat login and authentication gates before implementation |
| [Distribution and maintenance](https://github.com/koderi-dp/rust-mstsc/milestone/9) | Make delivery and fork updates repeatable | Validate package ownership, signing, rollback and CI coverage |

## Sequencing

[Plan 7 verification](https://github.com/koderi-dp/rust-mstsc/issues/16) and
[baseline design](https://github.com/koderi-dp/rust-mstsc/issues/14) can
proceed together. Use the same workload to decide whether QUIC should
expand beyond opt-in. Preserve the standard path for Microsoft hosts.
Keep Linux client work independent of the GNOME server feasibility decision.

See [development](development.md) for workflow, [architecture](architecture.md)
for boundaries and [fork management](ironrdp.md) for dependency decisions.
