# Testing and acceptance

Run from the root with the pinned Rust toolchain, Git and just 1.59+.
See [prerequisites](reference.md#prerequisites) and [host pitfalls](development.md).
On Windows install Git Bash, LLVM clang-cl and both MSVC targets.

```sh
just check
just test
just e2e
```

Check exit status and read skips. `just test` exercises workspace units,
supervisor and framebuffer tests. The end-to-end suites run serially on
the host architecture. They require loopback and do not install the service.

| Capability | Repeatable check | Independent evidence |
| --- | --- | --- |
| Backoff, stop rules, reconnect | `cargo test -p rmstsc-resilience`, supervisor, e2e_reconnect | Real Windows host with link loss, both idle and typing |
| Input and focus | rmstsc-input units, e2e_input | Test layouts, AltGr, fullscreen shortcuts, focus loss and reconnect |
| Framebuffer and GPU | framebuffer and renderer units | Compare matched frame captures, selected display path and device loss |
| Standalone server | e2e_server | mstsc and native GUI on a physical desktop, UDP and TCP, H.264 and bitmap |
| Service and agents | Server units, authorized SYSTEM checks | Test takeover, lock, unlock, clipboard, audio and clean removal on snapshots |
| Clipboard and audio | Platform tests where supported | Paste text, images and files both ways, check sound and switch devices |
| Platform builds | [CI](../.github/workflows/ci.yml) | Physical Windows x64 and ARM64. Linux CI alone cannot establish GPU performance |

Use [host checks](reference.md#manual-check-against-a-real-windows-host) and
[verification history](verification.md) for settings, machines and prior
results. Distinguish testing both halves of this project from interoperation
with independent clients and servers. Record the commit, OS, hardware,
commands, expected and observed behavior, skipped checks and cleanup.

## Transport checks

`just e2e` includes the client own_transport suite and server QUIC,
fallback, pause, input and frame tests. Run `just loss` for the longer controlled QUIC comparison. Use the
[Plan 7 lab procedure](hand-checks.md) only on an authorized test host.
Check the [transport targets](quic.md#measurable-targets) against actual
results and record incomplete checks separately.

## Privileged checks

Review the [justfile](../justfile) before running `just system-test`.
It copies binaries to a configured Windows lab host and can install a
temporary service. Use an authorized disposable host with the required
console login. Prepare a snapshot and independent recovery access.
Verify removal of temporary services and restore the snapshot after
driver tests. See [service recovery](reference.md#the-service-install-uninstall-recover-plan-6).

## CI and distribution

PRs and manual dispatch exercise Linux x64 and Windows x64 and ARM64. Linux
runs workspace checks and Windows x64 lints the platform crate. Each runs
tests and end-to-end checks. macOS ARM64 only builds the two clients: they
run there on the platform crate's fallbacks, and no test has run on a Mac.
Started by hand, that job also offers a release build as a download. A
successful build establishes only the capabilities exercised by that job.

Tests run once per change, on the PR, which is tested as its merge into
master. Merge master into the branch before merging the PR, so that run
covers what master receives. The push to master then only builds, to keep
the build cache. A change confined to documents, `tools/`, `.claude/` or
`.gitignore` builds nothing. The final `CI` job is the single result to
require on master. The Python helpers in `tools/` are tested locally with
`python -m unittest discover -s tools -p "test_*.py"`.

The [release workflow](../.github/workflows/release.yml) publishes CLI and GUI
archives on version tags. The standalone server and Windows service assets
have a separate build path. Review `just provider`, `just driver` and
`just windows-sessions-package` with the pinned fork before packaging.
Keep real signing and deployment outside routine CI.
