# Resilient Client Core Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A headless Rust RDP client, built on IronRDP's client engine, that survives link drops with backoff, falls back to a credential reconnect when the server's reconnect cookie is gone, and stops for the right reasons; proven by automated fault-injection tests on x64 and ARM64 Windows.

**Architecture:** IronRDP's `ironrdp-client` engine does the protocol. We add three crates around it: a pure-logic reconnect policy (`rmstsc-resilience`), a supervisor that drives an engine under that policy (`rmstsc-session`), and a TCP fault-injection proxy for tests (`rmstsc-chaos`). A thin CLI (`rmstsc`) runs a session headless and writes metrics.

**Tech Stack:** Rust (edition 2024, toolchain 1.94.1 to match IronRDP), Windows-native TLS, tokio, tokio-util, IronRDP pinned by git commit, clap, serde_json, tracing, rcgen (tests), just.

**Spec:** `docs/05-roadmap.md` (plan 1 and "Where IronRDP is weak"), `docs/04-spec-digest.md` (sections A.0, C.0, C.2, C.4), `docs/01-mstsc-reverse-engineering.md` (section 4).

## Global Constraints

- IronRDP dependency: `git = "https://github.com/Devolutions/IronRDP"`, `rev = "5f0c63d7db4e93ec759afaef003a968358e7eec2"`. Never a branch.
- `ironrdp-client` needs exactly one TLS feature; use `native-tls` (Windows Schannel). Verified 2026-12-09: `rustls` builds on x64 but fails on ARM64 because its `aws-lc-sys` dependency needs `clang-cl`, which is not installed; `native-tls` checks clean on ARM64 and has no C build step.
  - Update 2026-12-09 (later): LLVM 23 (clang-cl) was installed, `rustls` (aws-lc-rs) now checks clean on ARM64, and the workspace uses `rustls` instead of `native-tls`; this enabled certificate pinning and ARM64 e2e builds. The text above records the earlier state.
- The toolchain 1.94.1 needs `rustup target add aarch64-pc-windows-msvc` run once inside the workspace (targets are per toolchain).
- Toolchain: `rust-toolchain.toml` with `channel = "1.94.1"`, components `rustfmt`, `clippy`.
- Every crate must build for `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`.
- `rmstsc-resilience` has no dependencies outside `std` and takes time (`Instant`) and randomness (`jitter: f64`) as arguments. No clocks, no sleeping, no I/O inside it.
- The password is read only from the environment variable `RMSTSC_PASSWORD`. It never appears in command-line arguments, logs, metrics, `Debug` output or error messages.
- The reconnect cookie stays inside IronRDP's memory. We never read, log or store it (doc 04, C.0 item 2).
- IronRDP waits at most 30 seconds for the embedder's answer to a reconnect prompt and then adds a fixed 1 second delay of its own. Our delay before answering is therefore capped at 15 seconds.
- Workspace lints: `unsafe_code = "forbid"`, clippy `unwrap_used = "deny"` outside tests.
- Commit after every task with the message given in the task.

## Review Focus

1. **Wrong password.** A failed authentication must stop at once with `StopReason::AuthFailed`. Retrying can lock the account. Tests: Task 3 Step 1, Task 8 Step 1 (`wrong_password_is_not_retried`).
2. **User closes during a backoff wait.** The wait must end immediately and no further connection attempt may start. Test: Task 5 Step 1 (`close_during_backoff_stops_without_new_attempt`).
3. **Flapping link.** A server that accepts and drops within seconds must not reset the attempt counter each time, or the client retries forever at full speed. Test: Task 4 Step 1 (`short_connection_does_not_reset_attempts`).
4. **Host unreachable on the very first connect** (typo in the host name). The user expects an error within seconds, not 20 attempts over five minutes. Test: Task 4 Step 1 (`initial_connect_gives_up_after_three_attempts`).
5. **Password leaking into output.** Test: Task 9 Step 1 (`metrics_and_debug_output_do_not_contain_password`).

---

## File Structure

```
Cargo.toml                         workspace, shared deps, lints
rust-toolchain.toml
justfile                           check / test / e2e recipes for both targets
.gitignore
crates/
  rmstsc-resilience/               pure policy, std only
    src/lib.rs                     re-exports
    src/backoff.rs                 Backoff
    src/outcome.rs                 SessionEnd, ConnectFailure, StopReason, Verdict, verdict()
    src/controller.rs              Limits, Decision, ReconnectController
  rmstsc-session/                  supervisor + IronRDP adapter
    src/lib.rs
    src/engine.rs                  Engine trait, EngineEvent, Frame
    src/supervisor.rs              Supervisor, SessionEvent
    src/ironrdp_engine.rs          IronRdpEngine, Target
    tests/supervisor.rs            scripted fake engine
    tests/support/mod.rs           test RDP server + chaos wiring
    tests/e2e_reconnect.rs
  rmstsc-chaos/                    TCP fault proxy (dev tool)
    src/lib.rs                     ChaosProxy
    tests/proxy.rs
  rmstsc/                          CLI binary
    src/main.rs
    src/args.rs                    Args
    src/metrics.rs                 Metrics
    tests/cli.rs
```

---

### Task 1: Workspace pinned to IronRDP, building for both targets

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `justfile`, `.gitignore`
- Create: `crates/rmstsc-resilience/{Cargo.toml,src/lib.rs}`, `crates/rmstsc-session/{Cargo.toml,src/lib.rs}`, `crates/rmstsc-chaos/{Cargo.toml,src/lib.rs}`, `crates/rmstsc/{Cargo.toml,src/main.rs}`

**Interfaces:**
- Produces: workspace members `rmstsc-resilience`, `rmstsc-session`, `rmstsc-chaos`, `rmstsc`; `just check`, `just test`, `just e2e`.

- [ ] **Step 1: Write the workspace files**

`Cargo.toml`: `resolver = "3"`, `members = ["crates/*"]`, `[workspace.package]` with `edition = "2024"`, `license = "MIT OR Apache-2.0"`. `[workspace.dependencies]`:

```toml
ironrdp-client = { git = "https://github.com/Devolutions/IronRDP", rev = "5f0c63d7db4e93ec759afaef003a968358e7eec2", features = ["native-tls"] }
ironrdp-connector = { git = "https://github.com/Devolutions/IronRDP", rev = "5f0c63d7db4e93ec759afaef003a968358e7eec2" }
ironrdp-session = { git = "https://github.com/Devolutions/IronRDP", rev = "5f0c63d7db4e93ec759afaef003a968358e7eec2" }
ironrdp-server = { git = "https://github.com/Devolutions/IronRDP", rev = "5f0c63d7db4e93ec759afaef003a968358e7eec2" }
tokio = { version = "1", features = ["rt-multi-thread", "macros", "net", "time", "sync", "io-util", "test-util"] }
tokio-util = "0.7"
tracing = "0.1"
```

`[workspace.lints.rust] unsafe_code = "forbid"`; `[workspace.lints.clippy] unwrap_used = "deny"`. Each crate sets `[lints] workspace = true`.

`rmstsc-session` depends on `rmstsc-resilience`, `ironrdp-client`, `ironrdp-connector`, `ironrdp-session`, `tokio`, `tokio-util`, `tracing`. Each `lib.rs` starts empty; `main.rs` is `fn main() {}`.

`justfile`:

```just
targets := "x86_64-pc-windows-msvc aarch64-pc-windows-msvc"

check:
    for t in {{targets}}; do cargo check --workspace --all-targets --target $t || exit 1; done
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace --exclude rmstsc-session
    cargo test -p rmstsc-session --test supervisor

e2e:
    cargo test -p rmstsc-session --test e2e_reconnect -- --test-threads=1
```

`.gitignore`: `/target`, `*.log`, `metrics*.json`.

- [ ] **Step 2: Verify both targets build**

Run: `just check`
Expected: both `cargo check` runs and clippy finish with exit code 0.

`ironrdp-server` (dev-dependency, Task 8) may pull `aws-lc-sys` through its default features and break the ARM64 `--all-targets` check. If so, set `default-features = false` on it and enable its `rustls-ring` feature (see its README). Do not install a system package such as `clang-cl` without telling the user.

- [ ] **Step 3: Commit**

```bash
git add -A
git commit -m "chore: workspace pinned to IronRDP 5f0c63d, builds for x64 and arm64"
```

---

### Task 2: Backoff

**Files:**
- Create: `crates/rmstsc-resilience/src/backoff.rs`
- Modify: `crates/rmstsc-resilience/src/lib.rs` (`mod backoff; pub use backoff::Backoff;`)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Clone, Copy, Debug, PartialEq)]
  pub struct Backoff { pub base: Duration, pub cap: Duration }
  impl Default for Backoff   // base 250 ms, cap 15 s
  impl Backoff { pub fn delay(&self, attempt: u32, jitter: f64) -> Duration }
  ```

Rule: attempt 1 has no delay, because most drops are momentary. For attempt `n >= 2`, `step = min(cap, base * 2^(n-2))` and `delay = step/2 + (step/2) * jitter`. `jitter` is clamped to `0.0..=1.0`; NaN counts as `0.0`. The exponent saturates, so no attempt number can overflow.

- [ ] **Step 1: Write the failing tests** (in `backoff.rs`, `#[cfg(test)]`)

```rust
fn ms(n: u64) -> Duration { Duration::from_millis(n) }

#[test] fn first_attempt_is_immediate() {
    assert_eq!(Backoff::default().delay(1, 1.0), Duration::ZERO);
}
#[test] fn grows_exponentially_with_equal_jitter() {
    let b = Backoff::default();
    assert_eq!(b.delay(2, 0.0), ms(125));
    assert_eq!(b.delay(2, 1.0), ms(250));
    assert_eq!(b.delay(3, 1.0), ms(500));
    assert_eq!(b.delay(5, 0.5), ms(1500));
}
#[test] fn is_capped() {
    let b = Backoff::default();
    assert_eq!(b.delay(8, 1.0), ms(15_000));
    assert_eq!(b.delay(8, 0.0), ms(7_500));
    assert_eq!(b.delay(u32::MAX, 1.0), ms(15_000));
}
#[test] fn bad_jitter_is_clamped() {
    let b = Backoff::default();
    assert_eq!(b.delay(2, 7.0), ms(250));
    assert_eq!(b.delay(2, -1.0), ms(125));
    assert_eq!(b.delay(2, f64::NAN), ms(125));
}
#[test] fn attempt_zero_is_treated_as_first() {
    assert_eq!(Backoff::default().delay(0, 1.0), Duration::ZERO);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-resilience backoff`
Expected: FAIL, `Backoff` not found.

- [ ] **Step 3: Implement `Backoff`, `Default` and `delay` in `backoff.rs`**

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc-resilience backoff`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-resilience
git commit -m "feat(resilience): exponential backoff with equal jitter"
```

---

### Task 3: Session outcomes and the retry verdict

**Files:**
- Create: `crates/rmstsc-resilience/src/outcome.rs`
- Modify: `crates/rmstsc-resilience/src/lib.rs` (`mod outcome; pub use outcome::*;`)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum ConnectFailure { Auth, Negotiation, Network, Protocol }

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum SessionEnd { UserClosed, ServerClosed, TransportLost, ConnectFailed(ConnectFailure) }

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum StopReason { UserClosed, ServerClosed, AuthFailed, NegotiationFailed, AttemptsExhausted, OutageTooLong }

  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum Verdict { Stop(StopReason), Retry }

  pub fn verdict(end: SessionEnd) -> Verdict
  ```

Meaning of each `SessionEnd`: `UserClosed` the local user asked to close; `ServerClosed` the server ended the session deliberately (logoff, admin disconnect, replaced by another connection, policy); `TransportLost` the link failed during an active session; `ConnectFailed` a connection attempt did not reach the active state.

- [ ] **Step 1: Write the failing test**

```rust
#[test] fn verdict_table() {
    use ConnectFailure::*; use SessionEnd::*;
    assert_eq!(verdict(UserClosed), Verdict::Stop(StopReason::UserClosed));
    assert_eq!(verdict(ServerClosed), Verdict::Stop(StopReason::ServerClosed));
    assert_eq!(verdict(TransportLost), Verdict::Retry);
    assert_eq!(verdict(ConnectFailed(Auth)), Verdict::Stop(StopReason::AuthFailed));
    assert_eq!(verdict(ConnectFailed(Negotiation)), Verdict::Stop(StopReason::NegotiationFailed));
    assert_eq!(verdict(ConnectFailed(Network)), Verdict::Retry);
    assert_eq!(verdict(ConnectFailed(Protocol)), Verdict::Retry);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-resilience verdict_table`
Expected: FAIL, `verdict` not found.

- [ ] **Step 3: Implement the types and `verdict` in `outcome.rs`**

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc-resilience verdict_table`
Expected: 1 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-resilience
git commit -m "feat(resilience): session outcomes and retry verdict"
```

---

### Task 4: ReconnectController

**Files:**
- Create: `crates/rmstsc-resilience/src/controller.rs`
- Modify: `crates/rmstsc-resilience/src/lib.rs` (`mod controller; pub use controller::*;`)

**Interfaces:**
- Consumes: `Backoff::delay`, `SessionEnd`, `StopReason`, `verdict` (Tasks 2, 3).
- Produces:
  ```rust
  #[derive(Clone, Copy, Debug, PartialEq)]
  pub struct Limits {
      pub max_attempts: u32,        // default 20
      pub initial_attempts: u32,    // default 3
      pub max_outage: Duration,     // default 300 s
      pub stable_after: Duration,   // default 30 s
  }
  impl Default for Limits

  #[derive(Clone, Copy, Debug, PartialEq)]
  pub enum Decision { Stop(StopReason), RetryAfter { attempt: u32, delay: Duration } }

  pub struct ReconnectController { /* private */ }
  impl ReconnectController {
      pub fn new(backoff: Backoff, limits: Limits) -> Self;
      pub fn on_connected(&mut self, now: Instant);
      pub fn on_end(&mut self, end: SessionEnd, now: Instant, jitter: f64) -> Decision;
  }
  ```

Rules, in the order `on_end` applies them:
1. If `verdict(end)` is `Stop(r)`, return `Decision::Stop(r)`.
2. If a connection was established and lasted at least `stable_after` (`now - connected_at`), this is a new outage: reset the attempt counter to 0 and set the outage start to `now`. If no outage is in progress, set the outage start to `now`.
3. If `now - outage_start > max_outage`, return `Stop(OutageTooLong)`.
4. The limit is `initial_attempts` if `on_connected` has never been called, otherwise `max_attempts`. If the counter already equals the limit, return `Stop(AttemptsExhausted)`.
5. Increment the counter and return `RetryAfter { attempt: counter, delay: backoff.delay(counter, jitter) }`.

`on_connected` records `connected_at = now` and that a connection has been made. It does not reset the counter; only rule 2 does.

- [ ] **Step 1: Write the failing tests**

```rust
fn ctl() -> (ReconnectController, Instant) {
    (ReconnectController::new(Backoff::default(), Limits::default()), Instant::now())
}
fn s(n: u64) -> Duration { Duration::from_secs(n) }

#[test] fn drop_after_stable_session_retries_immediately_then_backs_off() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    let t1 = t0 + s(60);
    assert_eq!(c.on_end(SessionEnd::TransportLost, t1, 1.0),
               Decision::RetryAfter { attempt: 1, delay: Duration::ZERO });
    assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Network), t1 + s(1), 1.0),
               Decision::RetryAfter { attempt: 2, delay: Duration::from_millis(250) });
}
#[test] fn stops_after_max_attempts() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    let t1 = t0 + s(60);
    for n in 1..=20 {
        assert!(matches!(c.on_end(SessionEnd::TransportLost, t1, 0.0),
                         Decision::RetryAfter { attempt, .. } if attempt == n));
    }
    assert_eq!(c.on_end(SessionEnd::TransportLost, t1, 0.0),
               Decision::Stop(StopReason::AttemptsExhausted));
}
#[test] fn short_connection_does_not_reset_attempts() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    let mut t = t0 + s(60);
    assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 1, .. }));
    t += s(1); c.on_connected(t);          // reconnects...
    t += s(5);                              // ...and drops 5 s later
    assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 2, .. }));
}
#[test] fn stable_reconnection_resets_attempts() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    let mut t = t0 + s(60);
    c.on_end(SessionEnd::TransportLost, t, 0.0);
    c.on_end(SessionEnd::TransportLost, t, 0.0);
    t += s(1); c.on_connected(t);
    t += s(30);
    assert!(matches!(c.on_end(SessionEnd::TransportLost, t, 0.0), Decision::RetryAfter { attempt: 1, .. }));
}
#[test] fn outage_longer_than_budget_stops() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    let t1 = t0 + s(60);
    c.on_end(SessionEnd::TransportLost, t1, 0.0);
    assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Network), t1 + s(301), 0.0),
               Decision::Stop(StopReason::OutageTooLong));
}
#[test] fn initial_connect_gives_up_after_three_attempts() {
    let (mut c, t0) = ctl();
    let net = SessionEnd::ConnectFailed(ConnectFailure::Network);
    for n in 1..=3 {
        assert!(matches!(c.on_end(net, t0, 0.0), Decision::RetryAfter { attempt, .. } if attempt == n));
    }
    assert_eq!(c.on_end(net, t0, 0.0), Decision::Stop(StopReason::AttemptsExhausted));
}
#[test] fn stop_verdicts_pass_through() {
    let (mut c, t0) = ctl();
    assert_eq!(c.on_end(SessionEnd::ConnectFailed(ConnectFailure::Auth), t0, 0.0),
               Decision::Stop(StopReason::AuthFailed));
}
#[test] fn delay_never_exceeds_fifteen_seconds() {
    let (mut c, t0) = ctl();
    c.on_connected(t0);
    for _ in 0..20 {
        if let Decision::RetryAfter { delay, .. } = c.on_end(SessionEnd::TransportLost, t0 + s(60), 1.0) {
            assert!(delay <= s(15));
        }
    }
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-resilience controller`
Expected: FAIL, `ReconnectController` not found.

- [ ] **Step 3: Implement `Limits`, `Decision`, `ReconnectController` in `controller.rs`**

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc-resilience`
Expected: all tests pass (14 so far).

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-resilience
git commit -m "feat(resilience): reconnect controller with attempt and outage budgets"
```

---

### Task 5: Engine trait and Supervisor

**Files:**
- Create: `crates/rmstsc-session/src/engine.rs`, `crates/rmstsc-session/src/supervisor.rs`
- Modify: `crates/rmstsc-session/src/lib.rs`
- Test: `crates/rmstsc-session/tests/supervisor.rs`

**Interfaces:**
- Consumes: `ReconnectController`, `Decision`, `SessionEnd`, `StopReason` (Task 4).
- Produces:
  ```rust
  // engine.rs
  pub struct Frame { pub width: u16, pub height: u16, pub pixels: Vec<u32> }

  pub enum EngineEvent {
      Connected,
      /// The engine can resume with a reconnect cookie. Answer `true` to let it.
      ReconnectPrompt { respond: tokio::sync::oneshot::Sender<bool> },
      Reconnected,
      Frame(Frame),
      /// Always the last event of one engine run.
      Ended(SessionEnd),
  }

  /// One call = one connection attempt (plus any cookie reconnects the engine
  /// performs itself). The task ends after sending `Ended`. Cancelling `close`
  /// must make it send `Ended(SessionEnd::UserClosed)` promptly.
  pub trait Engine: Send + Sync + 'static {
      fn start(&self, events: tokio::sync::mpsc::Sender<EngineEvent>,
               close: tokio_util::sync::CancellationToken) -> tokio::task::JoinHandle<()>;
  }

  // supervisor.rs
  pub enum SessionEvent {
      Connecting { attempt: u32 },        // attempt 0 = first connect
      Connected,
      Reconnecting { attempt: u32, delay: Duration },
      Frame(Frame),
      Stopped(StopReason),
  }

  pub struct Supervisor<E: Engine> { /* private */ }
  impl<E: Engine> Supervisor<E> {
      pub fn new(engine: E, controller: ReconnectController) -> Self;
      /// Runs until a stop decision. Always sends `Stopped` last.
      pub async fn run(self, out: tokio::sync::mpsc::Sender<SessionEvent>,
                       close: tokio_util::sync::CancellationToken) -> StopReason;
  }
  ```

Behaviour:
- Emit `Connecting { attempt: 0 }`, call `engine.start`.
- `Connected` or `Reconnected` → `controller.on_connected(Instant::now())`, emit `Connected`.
- `Frame` → forward.
- `ReconnectPrompt` → `controller.on_end(TransportLost, now, jitter)`. On `RetryAfter { attempt, delay }`: emit `Reconnecting`, sleep `delay.saturating_sub(1 s)` (IronRDP adds its own second), answer `true`. On `Stop(r)`: answer `false`, cancel the engine, stop with `r`.
- `Ended(end)` → `controller.on_end(end, now, jitter)`. On `RetryAfter`: emit `Reconnecting`, sleep `delay`, emit `Connecting { attempt }`, call `engine.start` again. On `Stop(r)`: stop with `r`.
- `close` cancelled at any point, including during a sleep → stop with `StopReason::UserClosed` without starting another engine run.
- `jitter` comes from `fastrand::f64()` (add `fastrand = "2"` to this crate). Use `tokio::time::Instant` converted with `.into_std()` so paused-time tests work.

- [ ] **Step 1: Write the failing tests** in `tests/supervisor.rs`

A `ScriptedEngine` holds `Arc<Mutex<VecDeque<Vec<Step>>>>` and an `Arc<AtomicU32>` start counter. `enum Step { Emit(EngineEvent-builder), Wait(Duration), Prompt, WaitForClose }`. Each `start` pops one script and plays it; `Prompt` sends `ReconnectPrompt`, awaits the answer and records it in `Arc<Mutex<Vec<bool>>>`; `WaitForClose` awaits `close.cancelled()` then sends `Ended(UserClosed)`. All tests use `#[tokio::test(start_paused = true)]`. Helper `collect(rx) -> Vec<String>` maps events to short labels: `"connecting:0"`, `"connected"`, `"reconnecting:1"`, `"stopped:AuthFailed"` (frames omitted).

```rust
#[tokio::test(start_paused = true)]
async fn auth_failure_stops_without_retry() {
    // script 1: Ended(ConnectFailed(Auth))
    assert_eq!(labels, ["connecting:0", "stopped:AuthFailed"]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}
#[tokio::test(start_paused = true)]
async fn transport_loss_without_cookie_reconnects_with_new_engine_run() {
    // script 1: Connected, Wait(60 s), Ended(TransportLost)
    // script 2: Connected, WaitForClose      (test cancels `close` after seeing 2nd "connected")
    assert_eq!(labels, ["connecting:0", "connected", "reconnecting:1",
                        "connecting:1", "connected", "stopped:UserClosed"]);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}
#[tokio::test(start_paused = true)]
async fn cookie_prompt_is_answered_true_and_session_continues() {
    // script 1: Connected, Wait(60 s), Prompt, Emit(Reconnected), WaitForClose
    assert_eq!(answers, [true]);
    assert_eq!(labels, ["connecting:0", "connected", "reconnecting:1", "connected", "stopped:UserClosed"]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}
#[tokio::test(start_paused = true)]
async fn close_during_backoff_stops_without_new_attempt() {
    // script 1: Connected, Wait(60 s), Ended(TransportLost)
    // script 2: Ended(ConnectFailed(Network))        -> attempt 2, delay >= 125 ms
    // test: after seeing "reconnecting:2", cancel `close`
    assert_eq!(labels.last().unwrap(), "stopped:UserClosed");
    assert_eq!(starts.load(Ordering::SeqCst), 2);   // no third start
}
#[tokio::test(start_paused = true)]
async fn server_close_stops() {
    // script 1: Connected, Ended(ServerClosed)
    assert_eq!(labels, ["connecting:0", "connected", "stopped:ServerClosed"]);
}
#[tokio::test(start_paused = true)]
async fn gives_up_after_three_failed_initial_connects() {
    // scripts 1..=4: Ended(ConnectFailed(Network))
    assert_eq!(labels.last().unwrap(), "stopped:AttemptsExhausted");
    assert_eq!(starts.load(Ordering::SeqCst), 4);   // first try + 3 retries
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-session --test supervisor`
Expected: FAIL to compile, `Supervisor` not found.

- [ ] **Step 3: Implement `engine.rs` and `supervisor.rs` as specified**

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc-session --test supervisor`
Expected: 6 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-session
git commit -m "feat(session): supervisor driving an engine under the reconnect controller"
```

---

### Task 6: IronRDP engine adapter

**Files:**
- Create: `crates/rmstsc-session/src/ironrdp_engine.rs`
- Modify: `crates/rmstsc-session/src/lib.rs`

**Interfaces:**
- Consumes: `Engine`, `EngineEvent`, `Frame` (Task 5); from IronRDP at the pinned commit: `ironrdp_client::config::{Config, ConfigBuilder}`, `ironrdp_client::rdp::{RdpClient, RdpOutputEvent, AutoReconnectDecision}`, `ironrdp_client::output_channel::output_channel`, `ironrdp_connector::ConnectorErrorKind`, `ironrdp_session::GracefulDisconnectReason`.
- Produces:
  ```rust
  pub struct Target {
      pub host: String, pub port: u16,
      pub username: String, pub domain: Option<String>,
      pub password: Secret,
      pub width: u16, pub height: u16,
  }
  /// Holds a password. `Debug` and `Display` print `"***"`.
  pub struct Secret(String);
  impl Secret { pub fn new(s: String) -> Self; pub fn expose(&self) -> &str; }

  pub struct IronRdpEngine { /* private: Config */ }
  impl IronRdpEngine { pub fn new(target: &Target) -> anyhow::Result<Self>; }
  impl Engine for IronRdpEngine

  pub(crate) fn classify_connect_error(kind: &ConnectorErrorKind) -> ConnectFailure;
  pub(crate) fn classify_termination(result: &Result<GracefulDisconnectReason, impl Sized>) -> SessionEnd;
  ```

Mapping decisions:
- `classify_connect_error`: `Credssp(_)`, `AccessDenied`, `EntraAuth(_)`, `Rdstls(_)` → `Auth`; `Negotiation(_)` → `Negotiation`; `Encode(_)`, `Decode(_)` → `Protocol`; `Reason(_)`, `General`, `Custom` → `Network`.
- `classify_termination`: `Ok(UserInitiated)` → `UserClosed`; `Ok(ServerInitiated)` and `Ok(Other(_))` → `ServerClosed`; `Err(_)` → `TransportLost`.
- Event mapping: `Connected` → `Connected`; `AutoReconnected` → `Reconnected`; `Image { buffer, width, height }` → `Frame`; `AutoReconnecting { response, .. }` → `ReconnectPrompt`, translating the `bool` answer to `AutoReconnectDecision::Continue` / `Stop`; `ConnectionFailure(e)` → `Ended(ConnectFailed(classify_connect_error(e.kind())))`; `Terminated(r)` → `Ended(classify_termination(&r))`. All other output events are ignored in this plan.
- `start` builds `RdpClient::new(config.clone(), sender).with_auto_reconnect(20)`, spawns `run()`, and on `close.cancelled()` calls `input_sender().request_close()`. If the output channel closes without `Terminated` or `ConnectionFailure`, send `Ended(TransportLost)`.
- Config: `ConfigBuilder` with destination, username, optional domain, password, desktop width and height, `with_graphics_pipeline(true)`, `with_sound(false)`. Look up the exact constructor for the destination type in `crates/ironrdp-client/src/config.rs` at the pinned commit.

- [ ] **Step 1: Write the failing tests** (unit tests in `ironrdp_engine.rs`)

```rust
#[test] fn secret_is_redacted() {
    let s = Secret::new("hunter2".into());
    assert_eq!(format!("{s:?}"), "***");
    assert_eq!(s.expose(), "hunter2");
    let t = Target { host: "h".into(), port: 3389, username: "u".into(), domain: None,
                     password: s, width: 800, height: 600 };
    assert!(!format!("{t:?}").contains("hunter2"));
}
#[test] fn connect_errors_are_classified() {
    use ironrdp_connector::ConnectorErrorKind as K;
    assert_eq!(classify_connect_error(&K::AccessDenied), ConnectFailure::Auth);
    assert_eq!(classify_connect_error(&K::General), ConnectFailure::Network);
    assert_eq!(classify_connect_error(&K::Reason("x".into())), ConnectFailure::Network);
}
#[test] fn terminations_are_classified() {
    use ironrdp_session::GracefulDisconnectReason as R;
    assert_eq!(classify_termination(&Ok::<_, ()>(R::UserInitiated)), SessionEnd::UserClosed);
    assert_eq!(classify_termination(&Ok::<_, ()>(R::ServerInitiated)), SessionEnd::ServerClosed);
    assert_eq!(classify_termination(&Ok::<_, ()>(R::Other("x".into()))), SessionEnd::ServerClosed);
    assert_eq!(classify_termination(&Err::<R, _>(())), SessionEnd::TransportLost);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-session --lib`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `Secret`, `Target`, the two classifiers and `IronRdpEngine`**

- [ ] **Step 4: Run to verify pass, on both targets**

Run: `cargo test -p rmstsc-session --lib` then `just check`
Expected: 3 passed; both targets check clean.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-session
git commit -m "feat(session): IronRDP engine adapter with error classification"
```

---

### Task 7: Chaos proxy

**Files:**
- Create: `crates/rmstsc-chaos/src/lib.rs`
- Test: `crates/rmstsc-chaos/tests/proxy.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct ChaosProxy { /* private */ }
  impl ChaosProxy {
      /// Listens on 127.0.0.1:0 and forwards each connection to `upstream`.
      pub async fn start(upstream: std::net::SocketAddr) -> std::io::Result<Self>;
      pub fn addr(&self) -> std::net::SocketAddr;
      /// Abruptly closes every open connection (both directions).
      pub fn kill_connections(&self);
      /// While true, new connections are accepted and immediately closed.
      pub fn set_refuse(&self, refuse: bool);
      /// While true, bytes are read but not forwarded in either direction.
      pub fn set_blackhole(&self, on: bool);
      pub fn connections_accepted(&self) -> u64;
  }
  ```
  Dropping `ChaosProxy` stops the listener and closes all connections.

- [ ] **Step 1: Write the failing tests** (a local tokio echo server is the upstream)

```rust
#[tokio::test] async fn forwards_bytes_both_ways()        // write "ping", read "ping"
#[tokio::test] async fn kill_connections_closes_client()  // after kill, client read returns Ok(0) or Err within 1 s
#[tokio::test] async fn refuse_closes_new_connections()   // set_refuse(true): connect, read returns Ok(0)/Err within 1 s; set_refuse(false): echo works again
#[tokio::test] async fn blackhole_stops_forwarding()      // set_blackhole(true): write "ping", no reply within 300 ms; connection stays open
#[tokio::test] async fn counts_accepted_connections()     // two connects -> connections_accepted() == 2
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc-chaos`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `ChaosProxy`** with one task per connection, a shared `CancellationToken` generation for `kill_connections`, and atomics for the two flags.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc-chaos`
Expected: 5 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-chaos
git commit -m "feat(chaos): TCP fault-injection proxy for tests"
```

---

### Task 8: End-to-end reconnect tests

**Files:**
- Create: `crates/rmstsc-session/tests/support/mod.rs`, `crates/rmstsc-session/tests/e2e_reconnect.rs`
- Modify: `crates/rmstsc-session/Cargo.toml` (dev-dependencies: `rmstsc-chaos`, `ironrdp-server`, `rcgen`, `anyhow`)

**Interfaces:**
- Consumes: `IronRdpEngine`, `Target`, `Secret`, `Supervisor`, `SessionEvent`, `ChaosProxy`.
- Produces (test support only):
  ```rust
  pub struct TestServer { pub addr: SocketAddr, /* shutdown handle */ }
  /// In-process RDP server: TLS with a self-signed certificate generated by
  /// rcgen, user "user" / password "pass", a static 800x600 solid-colour desktop.
  pub async fn spawn_test_server() -> anyhow::Result<TestServer>;
  pub fn target(addr: SocketAddr, password: &str) -> Target;
  ```
  Adapt `spawn_test_server` from IronRDP's `crates/ironrdp/examples/server.rs` at the pinned commit (same builder calls, TLS security, no sound or clipboard).

- [ ] **Step 1: Write the failing tests** in `e2e_reconnect.rs` (real time, each wrapped in `tokio::time::timeout(Duration::from_secs(60), ...)`)

```rust
#[tokio::test] async fn connects_and_receives_a_frame() {
    // server <- proxy <- supervisor; expect Connected then a Frame with width 800, height 600
}
#[tokio::test] async fn recovers_after_connection_is_killed() {
    // wait for Connected + first Frame; proxy.kill_connections();
    // expect Reconnecting{..} then Connected within 10 s; proxy.connections_accepted() >= 2
}
#[tokio::test] async fn recovers_after_short_outage() {
    // wait for Connected; set_refuse(true); kill_connections(); sleep 3 s; set_refuse(false);
    // expect Connected again within 20 s of lifting the refusal
}
#[tokio::test] async fn wrong_password_is_not_retried() {
    // target(addr, "wrong"); expect Stopped(AuthFailed); proxy.connections_accepted() == 1
}
#[tokio::test] async fn user_close_stops_cleanly() {
    // wait for Connected; cancel close; expect Stopped(UserClosed) within 5 s
}
```

- [ ] **Step 2: Run to verify failure**

Run: `just e2e`
Expected: FAIL to compile, `support` missing.

- [ ] **Step 3: Implement `tests/support/mod.rs`**

- [ ] **Step 4: Run to verify pass**

Run: `just e2e`
Expected: 5 passed.

If `wrong_password_is_not_retried` shows the failure arriving as a kind other than those mapped to `Auth` in Task 6, print the observed `ConnectorErrorKind`, extend `classify_connect_error` and its unit test to cover it, and re-run both.

- [ ] **Step 5: Commit**

```bash
git add crates/rmstsc-session
git commit -m "test(session): end-to-end reconnect tests through the chaos proxy"
```

---

### Task 9: Headless CLI with metrics

**Files:**
- Create: `crates/rmstsc/src/args.rs`, `crates/rmstsc/src/metrics.rs`
- Modify: `crates/rmstsc/src/main.rs`, `crates/rmstsc/Cargo.toml` (deps: `rmstsc-session`, `rmstsc-resilience`, `clap` with `derive`, `serde` with `derive`, `serde_json`, `tokio`, `tokio-util`, `tracing`, `tracing-subscriber`, `anyhow`)
- Test: `crates/rmstsc/tests/cli.rs`
- Create: `README.md`

**Interfaces:**
- Consumes: `Supervisor`, `SessionEvent`, `IronRdpEngine`, `Target`, `Secret`, `ReconnectController`, `Backoff`, `Limits`, `StopReason`.
- Produces:
  ```rust
  // args.rs
  #[derive(clap::Parser, Debug)]
  pub struct Args {
      pub host: String,
      #[arg(long, default_value_t = 3389)] pub port: u16,
      #[arg(long)] pub user: String,
      #[arg(long)] pub domain: Option<String>,
      #[arg(long, default_value_t = 1280)] pub width: u16,
      #[arg(long, default_value_t = 720)] pub height: u16,
      /// Stop after this many seconds (0 = run until Ctrl+C).
      #[arg(long, default_value_t = 0)] pub duration: u64,
      /// Write metrics JSON here on exit.
      #[arg(long)] pub metrics: Option<std::path::PathBuf>,
  }
  pub fn target_from(args: &Args, password: String) -> Target;

  // metrics.rs
  #[derive(Default, serde::Serialize, Debug, PartialEq)]
  pub struct Metrics {
      pub connects: u32,
      pub reconnect_attempts: u32,
      pub frames: u64,
      pub first_connect_ms: Option<u64>,
      pub outages_ms: Vec<u64>,          // time from Reconnecting to the next Connected
      pub stop_reason: Option<String>,
  }
  impl Metrics { pub fn record(&mut self, event: &SessionEvent, elapsed_since_start: Duration); }
  ```
- Exit codes: 0 for `UserClosed` or duration reached; 2 `AuthFailed`; 3 `NegotiationFailed`; 4 `ServerClosed`; 5 `AttemptsExhausted` or `OutageTooLong`; 64 when `RMSTSC_PASSWORD` is not set, with the message `RMSTSC_PASSWORD is not set` on stderr.
- One log line per `SessionEvent` except frames, through `tracing` at info level.

- [ ] **Step 1: Write the failing tests** in `tests/cli.rs`

```rust
#[test] fn metrics_records_outage_duration() {
    // Connecting{0} @0, Connected @400ms, Frame, Reconnecting{1} @10_000ms,
    // Connecting{1} @10_000ms, Connected @12_500ms, Stopped(UserClosed)
    // => connects 2, reconnect_attempts 1, frames 1, first_connect_ms Some(400),
    //    outages_ms [2500], stop_reason Some("UserClosed")
}
#[test] fn missing_password_exits_64() {
    // run the binary (env!("CARGO_BIN_EXE_rmstsc")) with RMSTSC_PASSWORD removed:
    // exit code 64, stderr contains "RMSTSC_PASSWORD is not set"
}
#[test] fn metrics_and_debug_output_do_not_contain_password() {
    // target_from(&args, "hunter2".into()): format!("{:?}") does not contain "hunter2";
    // serde_json::to_string(&Metrics::default()) does not contain "hunter2"
}
#[test] fn password_is_not_a_command_line_option() {
    // Args::try_parse_from(["rmstsc", "h", "--user", "u", "--password", "x"]) is Err
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p rmstsc`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `args.rs`, `metrics.rs` and `main.rs`** (Ctrl+C and the `--duration` timer both cancel the close token).

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p rmstsc` then `just check`
Expected: 4 passed; both targets check clean.

- [ ] **Step 5: Write `README.md`**

Sections: what this is (one paragraph, linking `docs/05-roadmap.md`); build (`just check`, `just test`, `just e2e`); run (PowerShell example setting `$env:RMSTSC_PASSWORD` then `cargo run -p rmstsc -- <host> --user <name> --duration 60 --metrics metrics.json`); exit codes table; a manual check against a real Windows host: start a session, disable and re-enable the network adapter for 5 seconds, confirm the log shows `Reconnecting` then `Connected` and that `outages_ms` has one entry.

- [ ] **Step 6: Commit**

```bash
git add crates/rmstsc README.md
git commit -m "feat(cli): headless client with metrics and exit codes"
```

---

## Done means

- `just check`, `just test` and `just e2e` pass on this machine.
- `cargo build --release --target aarch64-pc-windows-msvc -p rmstsc` produces a binary.
- The manual check in the README has been run once against a real Windows host and the resulting `metrics.json` is attached to the final report. If no host is available, say so; do not claim it.
