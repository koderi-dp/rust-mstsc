# Windowed Client Implementation Plan (plan 2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

> **Status: ready (2026-12-09).** The four open decisions were answered by the user on 2026-12-09; see "Decisions" at the end.

**Goal:** A windowed RDP client that a person can use every day on Windows (x64 and ARM64): it shows the remote desktop, sends keyboard and mouse, resizes the remote desktop with the window, shares the clipboard, plays audio, and keeps the session through link drops with a visible reconnect banner. It is built on the plan 1 core, so every resilience property of plan 1 still holds.

**Platform focus:** Windows is the platform that is built, tested and verified by hand in this plan. Linux is built and tested (unit and end-to-end) in CI (GitHub Actions) and in WSL, so it does not break while Windows is the focus; Linux features (clipboard, audio, manual checks) come after the Windows work. No GPU-accelerated Linux is available (see `docs/verification.md`, WSLg renders with `llvmpipe`). macOS is not part of this plan.

**Architecture:** The plan 1 supervisor keeps owning the connection. Two things are added to the session layer: an input path that survives reconnects, and a shared framebuffer that never loses a dirty region. A new pure crate translates winit keyboard and mouse events into RDP input. A new renderer crate uploads the framebuffer into a wgpu texture and draws it scaled, with egui on top for the reconnect banner and the connection dialog. A new window binary ties them together. Everything that differs by operating system is reached through an interface with one implementation per OS and a fallback (see "Platform adapters" below); the window code never calls an OS API directly. Decoding stays on the CPU (IronRDP's default); zero-copy GPU decode is plan 3.

## Platform adapters

The shared code (session, reconnect, input translation, renderer, window, egui) is one code base. Each OS-specific capability is a trait in `rmstsc-platform`, with one module per OS and a fallback module used where no implementation exists yet. The window gets an adapter from a constructor in `rmstsc-platform` (`rmstsc_platform::system_key_capture()`, `::clipboard()`, `::credential_store()`), which picks the implementation with `cfg(target_os)`. Adding Linux or macOS support later means adding a module, not changing the window.

| Capability | Interface | Windows (this plan) | Linux (after Windows) | macOS (later) | Fallback |
|---|---|---|---|---|---|
| Window and input events | winit (portable) | Win32 | X11, Wayland | AppKit | n/a |
| Rendering | wgpu (portable) | DirectX 12 | Vulkan | Metal | n/a |
| Audio playback | IronRDP `sound` feature (cpal) | WASAPI | ALSA | CoreAudio | n/a |
| Clipboard | `ClipboardAdapter` (wraps IronRDP's `CliprdrBackendFactory`) | `WinClipboard`, OLE initialised once | X11/Wayland backend | `MacClipboard` | none: clipboard off |
| Saved passwords | `CredentialStore` | Credential Manager (`keyring`) | Secret Service (`keyring`) | Keychain (`keyring`) | in-memory only, nothing stored |
| System keys (Windows key, Alt+Tab) | `SystemKeyCapture` | low-level keyboard hook | X11 grab, Wayland keyboard-shortcuts-inhibit | event tap (Accessibility permission) | no capture: keys stay local |
| Hardware H.264 decode (plan 3) | IronRDP `H264Decoder`, extended | Media Foundation + D3D11 | VA-API or Vulkan Video | VideoToolbox | software decode |

Rules:

- The traits use only portable types (winit `KeyCode`, `Secret`, IronRDP types). No OS type crosses the interface.
- Every trait has a fallback module that compiles everywhere, and a test that the fallback does nothing harmful (`fallback_*` tests run on every CI platform).
- Every OS module has its own tests, run on that OS in CI; tests that need a person are in the Task 10 checklist.
- `unsafe` appears only inside OS modules of `rmstsc-platform`.
- The window asks an adapter what it can do (`is_available()`) and adapts its UI: no "Remember password" box without a store, no clipboard indicator without a clipboard.

**Tech Stack:** Rust 1.100.1 (was 1.94.1 until 2026-12-10), IronRDP at `5f0c63d7db4e93ec759afaef003a968358e7eec2` (features `rustls`, `clipboard`, `sound`), `ironrdp-input` (same commit), winit 0.30.13, wgpu 29.0.4, egui / egui-wgpu / egui-winit 0.35.0, `keyring` 4.2.0 (feature `v1`, which keyring 4 requires and which includes the Windows Credential Manager store; Rust 1.88+), `windows` crate (platform crate only), tokio, tracing, just, GitHub Actions.

**Spec and references:** `docs/05-roadmap.md` (plan 2), `docs/03-mstsc-gpu-pipeline.md` (section 3, present resilience), IronRDP's own viewer at the pinned commit (`crates/ironrdp-viewer`: `keymap.rs`, `clipboard.rs`, `app.rs`, `main.rs`), which uses the same winit version and shows how IronRDP expects input, cursor, clipboard and resize to be wired.

## Facts checked while writing this plan (2026-12-09)

- Upgraded 2026-12-10: Rust 1.100.1, egui 0.38.0, wgpu 30.0.2, winit 0.30.13 (unchanged). The text below records the first choice: egui 0.38 needs Rust 1.95; the toolchain was pinned to 1.94.1 to match IronRDP, so egui was 0.35.0. In a throwaway project, egui 0.35 resolves to wgpu 29.0.4 and winit 0.30.13.
- IronRDP delivers pixels as packed `0x00RRGGBB` `u32` (`RdpOutputEvent::Image`, and `DesktopUpdate` when the client is built with `RdpClient::with_desktop_updates()`). On little-endian hardware those bytes are B, G, R, 0: a `Bgra8Unorm` texture with alpha ignored.
- `DesktopUpdate` carries only a dirty region. The plan 1 adapter drops frames when the channel is full (`offer_frame`); that is harmless for full snapshots but would corrupt the picture for regions. Task 3 exists for this reason.
- Input goes in as `RdpInputEvent` through `RdpClient::input_sender()`: `FastPath(...)` for keyboard and mouse, `Resize { width, height, scale_factor, physical_size }` for the desktop size, `Close`. `ironrdp-input::Database` keeps key and button state, turns `Operation`s into fast-path events, and `release_all()` lifts every held key.
- A new `RdpClient` (and input sender) is created for every engine run, so an input handle held by the window must outlive engine runs.
- Clipboard on Windows: `ironrdp_cliprdr_native::WinClipboard::with_file_transfer(proxy, true)` plus `RdpClient::with_cliprdr_backend_factory`. It needs `OleInitialize` on the main thread first, which is `unsafe`.
- Audio: the `sound` feature and `ConfigBuilder::with_sound(true)`; playback is done inside IronRDP.
- Windows key, Alt+Tab and Ctrl+Esc never reach a winit window; capturing them needs a low-level keyboard hook (`SetWindowsHookExW(WH_KEYBOARD_LL)`), which is `unsafe`.

## Global Constraints

- IronRDP stays pinned to `5f0c63d7db4e93ec759afaef003a968358e7eec2`. Add `ironrdp-input` and `ironrdp-cliprdr-native` to `[workspace.dependencies]` with the same `git` and `rev`.
- winit, wgpu and egui crates are pinned with `=` versions (`=0.30.13`, `=30.0.2`, `=0.38.0` since 2026-12-10). An upgrade is a deliberate task, because the toolchain pin limits what is compatible.
- `unsafe` is allowed only in `rmstsc-platform` (decided 2026-12-09, see `CLAUDE.md`). Every unsafe block has a `// SAFETY:` comment and is exercised by a test or, for the keyboard hook, by the manual checklist in Task 10. All other crates keep `unsafe_code = "forbid"`.
- Every crate builds and passes its tests on Windows (x64, ARM64) and Linux. OS-specific code lives only in `rmstsc-platform`'s OS modules, behind `cfg(target_os)`, with a fallback module for every other OS (see "Platform adapters"). The IronRDP adapter in `rmstsc-session` may use `cfg` only where IronRDP's own API requires it.
- The password rules of plan 1 stay: never in arguments, logs, metrics, `Debug` output or error text; never retried after an authentication failure. The window gets the password from its dialog and, if the user ticks "Remember password", from Windows Credential Manager (Decision 1); the CLI keeps `RMSTSC_PASSWORD`.
- The window thread never waits on the network. Session events reach it through winit's `EventLoopProxy`; input leaves it through a non-blocking channel.
- Held keys must never stick: all keys and buttons are released on focus loss, before every reconnect and on close.
- Fail with a failing test first for every behaviour that can be tested without a window or a person. Commit after every task with the message given in the task.

## Review Focus

1. **Stuck keys.** Alt held while the window loses focus, or while the link drops, must not stay pressed on the server. Tests: Task 2 (`input_releases_all_keys_after_reconnect`), Task 4 (`focus_loss_releases_everything`, `reset_forgets_held_keys_and_synchronizes_lock_keys`).
2. **Lost picture regions.** No dirty region may be dropped, however slow the window is. Test: Task 3 (`slow_consumer_still_sees_every_region`).
3. **UI thread blocking.** Rendering and input must keep working while the session is reconnecting. Manual check in Task 10 (window stays responsive with Wi-Fi off).
4. **Resizing must never drop the session.** The window scales the picture and sends no resize requests (decided 2026-12-10, see Task 6). Manual check: Task 10, item 4.
5. **Password exposure** through the new dialog or new log lines. Test: Task 7 (`dialog_state_debug_hides_password`) and the existing CLI tests.
6. **`unsafe` scope.** Review every block in `rmstsc-platform`; nothing else may contain `unsafe`.
7. **Adapter boundary.** `rmstsc-gui` must contain no `cfg(windows)` code and no Windows API calls; every OS-specific capability goes through a `rmstsc-platform` trait with a fallback. Check: `rg "cfg\(windows\)|windows::" crates/rmstsc-gui` finds nothing.

---

## File Structure

```
.github/workflows/ci.yml            Windows x64 build+test+e2e; Windows ARM64 if a hosted runner is available (Decision 4); Linux check+test+e2e
Cargo.toml                          new workspace deps (ironrdp-input, ironrdp-cliprdr-native, winit, wgpu, egui*)
crates/
  rmstsc-session/                   (plan 1) gains input path and shared framebuffer
    src/engine.rs                   Engine::start takes an InputSource; FramebufferEvent
    src/input.rs                    SessionInput, InputHandle (survives reconnects)
    src/framebuffer.rs              SharedFramebuffer: applies DesktopUpdates, tracks dirty rect
    src/ironrdp_engine.rs           with_desktop_updates, forwards input, release-all on (re)connect
    src/supervisor.rs               passes the input source to each engine run
    tests/supervisor.rs, tests/e2e_reconnect.rs, tests/e2e_input.rs (new)
  rmstsc-input/                     pure: winit events -> ironrdp-input operations
    src/keymap.rs                   KeyCode -> PC/AT set-1 scancode (adapted from ironrdp-viewer, attributed)
    src/translate.rs                InputTranslator: keys, buttons, wheel, move, focus loss
  rmstsc-render/                    wgpu renderer
    src/renderer.rs                 Renderer: texture, partial upload, draw
    src/scale.rs                    ScaleMode (Fit, Stretch, Native) -> viewport math, pure
    src/shader.wgsl                 fullscreen triangle, sample BGRA, ignore alpha
    tests/headless.rs               offscreen render on a fallback adapter, pixel comparison
  rmstsc-platform/                  OS adapters; the only crate allowed `unsafe`
    src/lib.rs                      traits + constructors that pick the module by cfg(target_os)
    src/clipboard.rs                trait ClipboardAdapter
    src/credentials.rs              trait CredentialStore
    src/system_keys.rs              trait SystemKeyCapture + pure capture policy
    src/fallback.rs                 fallback implementations of all three traits
    src/windows/clipboard.rs        OleInitialize + WinClipboard
    src/windows/credentials.rs      keyring (Credential Manager)
    src/windows/keyboard_hook.rs    WH_KEYBOARD_LL hook, fullscreen only (Decision 2)
  rmstsc-gui/                       the window binary `rmstsc-gui`
    src/main.rs                     args, logging, event loop
    src/app.rs                      winit ApplicationHandler: window, session wiring, cursor, fullscreen
    src/overlay.rs                  egui: reconnect banner, status
    src/dialog.rs                   egui: connection dialog with password field and "Remember password"
  rmstsc/                           (plan 1) headless CLI, adapted to the new Engine signature only
```

---

### Task 1: Dependencies, new crates and CI

**Files:**
- Modify: `Cargo.toml` (workspace deps), `justfile` (new crates are covered by `--workspace`; add `gui` recipe: `cargo run -p rmstsc-gui --`)
- Create: `crates/rmstsc-input`, `crates/rmstsc-render`, `crates/rmstsc-platform`, `crates/rmstsc-gui` (each `Cargo.toml` with `[lints] workspace = true`, empty `lib.rs` / `main.rs`)
- Create: `.github/workflows/ci.yml`

**Interfaces:**
- Produces: the new crates compile on Windows and Linux; CI runs on every push to a branch and on pull requests.

- [ ] **Step 1:** Add to `[workspace.dependencies]`: `ironrdp-input` and `ironrdp-cliprdr-native` (git, same rev); `winit = "=0.30.13"`; `wgpu = "=29.0.4"`; `egui = "=0.35.0"`, `egui-wgpu = "=0.35.0"`, `egui-winit = "=0.35.0"`; `keyring = { version = "=4.2.0", default-features = false, features = ["v1"] }` (keyring 4 refuses to build without `v1` or `cli`; on Windows `v1` brings only the Credential Manager store; used as a Windows-only dependency); `windows` with the Win32 features the platform crate needs (`Win32_Foundation`, `Win32_System_Ole`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Input_KeyboardAndMouse`). Enable `clipboard` and `sound` on `ironrdp-client`.
- [ ] **Step 2:** A crate that uses `[lints] workspace = true` cannot override single workspace lints, so `rmstsc-platform/Cargo.toml` does not inherit them and lists its own: `[lints.rust] unsafe_op_in_unsafe_fn = "deny"` (with `unsafe_code` left at its default, allowed) and `[lints.clippy] unwrap_used = "deny"`, `undocumented_unsafe_blocks = "deny"`. All other crates keep `[lints] workspace = true`, which forbids `unsafe`.
- [ ] **Step 3:** Run `just check` on Windows and in WSL (`~/src/rust-mstsc`). Expected: both pass. If `sound` or `clipboard` breaks the ARM64 Windows build or the Linux build, stop and report which dependency fails; do not drop the feature silently.
- [ ] **Step 4:** Write `ci.yml`:
  - `windows-latest` (x64): install LLVM (`clang-cl`) and the ARM64 target, `just check`, `just test`, `just e2e`, `cargo build --release -p rmstsc -p rmstsc-gui`, upload both exes as artifacts.
  - Windows ARM64 (Decision 4): a job on GitHub's hosted Windows ARM64 runner (`windows-11-arm`) running `just test`, `just e2e` and the release build, with the ARM64 exes as artifacts. Check first whether this private repository can use that runner; if it cannot, leave the job out, say so in the commit message, and ARM64 stays verified on the Snapdragon laptop (Task 10).
  - `ubuntu-latest`: apt packages from the README Linux section, `just check`, `just test`, `just e2e`, `cargo build --release -p rmstsc -p rmstsc-gui`, upload both binaries as artifacts.
  - Cache cargo registry and `target/`. Pin `just` 1.59.0.
- [ ] **Step 5:** Push the branch and confirm all CI jobs are green. Expected: green on all jobs; if a hosted runner lacks a package, fix the workflow, not the code.
- [ ] **Step 6:** Commit: `chore: crates and CI for the windowed client`

---

### Task 2: Input path that survives reconnects

**Files:**
- Create: `crates/rmstsc-session/src/input.rs`
- Modify: `engine.rs`, `supervisor.rs`, `ironrdp_engine.rs`, `lib.rs`, `tests/supervisor.rs`, `crates/rmstsc/src/main.rs`
- Create: `crates/rmstsc-session/tests/e2e_input.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum SessionInput {
      FastPath(SmallVec<[FastPathInputEvent; 2]>),
      Resize { width: u16, height: u16, scale_factor: u32 },
  }
  // SessionEvent gains InputReset: the window must clear its key and button state.
  /// Cloneable, non-blocking; input sent while disconnected is discarded.
  pub struct InputHandle { /* mpsc::Sender<SessionInput> */ }
  impl InputHandle { pub fn send(&self, input: SessionInput) -> bool; }
  pub struct InputSource { /* receiver side, owned by the supervisor */ }
  pub fn input_channel(capacity: usize) -> (InputHandle, InputSource);
  // Engine::start gains `input: &mut InputSource` (borrowed for the run).
  ```
- Consumes: `RdpClient::input_sender()`, `RdpInputEvent::{FastPath, Resize}`.

- [ ] **Step 1: Failing tests.** In `tests/supervisor.rs`, a scripted fake engine records the input it receives: `input_reaches_the_current_engine_run` (send key events while connected, expect them in the run), `input_while_disconnected_is_discarded` (input sent before the first connection and during the backoff is never replayed into a session), `input_while_a_reconnect_prompt_waits_is_discarded` (the same while a cookie reconnect runs), `input_releases_all_keys_after_reconnect` (the supervisor emits `SessionEvent::InputReset` before every `Connected`, cookie reconnects included, so the window clears its key state). In `tests/e2e_input.rs`, extend the test server in `tests/support` to record received fast-path input; `keyboard_reaches_the_server` sends press/release of `A` and asserts the server saw both scancodes.
- [ ] **Step 2:** Run `just test` and the new e2e test. Expected: compile failure or failing assertions.
- [ ] **Step 3: Implement.** The supervisor owns the `InputSource` and lends it to each run. The IronRDP adapter forwards `SessionInput` to the run's `RdpInputSender` (`FastPath` as is; `Resize` with `physical_size: None`). The supervisor forwards input only while a connection is up and drains what queued while it was down before announcing the next connection. Key state lives on the window side (`InputTranslator`, Task 4), so a held key cannot stick across a reconnect: every new connection starts with no keys held on the server, and on `InputReset` the window clears its own state and then sends a synchronize event (`ironrdp_input::synchronize_event`) with the local Caps Lock, Num Lock and Scroll Lock state. The window sends it, not the adapter, because only the window knows the local lock-key state. Releasing everything on focus loss or close is sent as the key-up events the translator computes, while connected. The headless CLI sends no input.
- [ ] **Step 4:** Run `just test`, `just e2e`, and the new e2e test. Expected: pass; plan 1 tests unchanged.
- [ ] **Step 5:** Commit: `feat: session input path that survives reconnects`

---

### Task 3: Shared framebuffer that never loses a region

**Files:**
- Create: `crates/rmstsc-session/src/framebuffer.rs`
- Modify: `ironrdp_engine.rs` (build the client with `with_desktop_updates()`), `engine.rs`, `supervisor.rs`, `lib.rs`; `crates/rmstsc/src/metrics.rs` (frames counted from notifications)

**Interfaces:**
- Produces:
  ```rust
  /// Owned by the session side, read by the window. Applying an update never blocks on the reader.
  pub struct SharedFramebuffer { /* Arc<Mutex<Inner>> */ }
  pub struct FrameSnapshot<'a> { pub width: u16, pub height: u16, pub pixels: &'a [u32], pub dirty: Rect }
  impl SharedFramebuffer {
      pub fn apply(&self, update: &DesktopUpdate);      // copy region, grow dirty rect, bump generation
      pub fn take_dirty<R>(&self, f: impl FnOnce(FrameSnapshot<'_>) -> R) -> Option<R>; // None if nothing changed
      pub fn generation(&self) -> u64;
  }
  // SessionEvent::Frame(Frame) is replaced by SessionEvent::FrameReady (no pixels; coalescing notification).
  ```

- [ ] **Step 1: Failing tests** (unit, in `framebuffer.rs`): `region_is_copied_into_place`, `dirty_rect_is_the_union_of_regions`, `take_dirty_clears_the_dirty_rect`, `size_change_resets_and_marks_everything_dirty`, `slow_consumer_still_sees_every_region` (apply 1000 regions without reading, then one `take_dirty` returns a rect covering all of them and pixels equal to the last values).
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** The adapter applies every `DesktopUpdate` to the framebuffer on the engine thread and sends `FrameReady` with `offer_frame` semantics (dropping a notification is harmless now). The framebuffer survives reconnects; a new desktop size from the server resets it.
- [ ] **Step 4:** Run `just test` and `just e2e`. `connects_and_receives_a_frame` must still pass (it now checks the framebuffer contents instead of a frame event).
- [ ] **Step 5:** Commit: `feat: shared framebuffer fed by desktop updates`

---

### Task 4: Keyboard and mouse translation

**Files:**
- Create: `crates/rmstsc-input/src/keymap.rs`, `src/translate.rs`, `src/lib.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct InputTranslator { /* ironrdp_input::Database, desktop size, viewport */ }
  impl InputTranslator {
      pub fn key(&mut self, code: winit::keyboard::KeyCode, pressed: bool) -> SmallVec<[FastPathInputEvent; 2]>;
      pub fn mouse_button(&mut self, button: winit::event::MouseButton, pressed: bool) -> SmallVec<..>;
      pub fn mouse_move(&mut self, window_x: f64, window_y: f64) -> SmallVec<..>; // maps through the viewport
      pub fn wheel(&mut self, delta: winit::event::MouseScrollDelta) -> SmallVec<..>;
      pub fn focus_lost(&mut self) -> SmallVec<..>;   // release_all
      /// On SessionEvent::InputReset: forget all held keys and buttons without sending key-ups
      /// (the new connection has none held), then return the synchronize event for the lock keys.
      pub fn reset(&mut self, locks: LockKeys) -> SmallVec<..>;
      pub fn set_viewport(&mut self, viewport: rmstsc_render::Viewport); // or a local copy of the struct
  }
  ```

- [ ] **Step 1: Failing tests:** `letters_digits_and_modifiers_map_to_set1_scancodes` (table-driven), `extended_keys_set_the_extended_flag` (arrows, right Ctrl/Alt, Insert/Delete/Home/End, numpad Enter), `pause_is_not_mapped` (as in IronRDP's viewer), `mouse_position_is_mapped_through_a_letterboxed_viewport`, `positions_outside_the_desktop_are_clamped`, `wheel_lines_and_pixels_become_rotations`, `focus_loss_releases_everything`, `reset_forgets_held_keys_and_synchronizes_lock_keys` (after `reset`, releasing a key held before it sends nothing, and the returned event carries the given Caps/Num/Scroll Lock state), `repeated_press_is_sent_as_repeat_not_ignored`. Where the local lock-key state comes from (winit does not report it) is decided in Task 6; `LockKeys` is a plain struct of three booleans so the translator stays pure.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** Adapt the KeyCode table from `ironrdp-viewer/src/keymap.rs` at the pinned commit (MIT/Apache-2.0; keep a header comment naming the source file and commit). Use `ironrdp_input::Database` for state.
- [ ] **Step 4:** Run `just test`. Expected: pass on Windows and Linux in CI.
- [ ] **Step 5:** Commit: `feat: winit keyboard and mouse to RDP input`

---

### Task 5: Renderer

**Files:**
- Create: `crates/rmstsc-render/src/{lib.rs,renderer.rs,scale.rs,shader.wgsl}`, `tests/headless.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum ScaleMode { Fit, Stretch, Native }
  pub struct Viewport { pub x: f32, pub y: f32, pub width: f32, pub height: f32 } // in window pixels
  pub fn viewport(window: (u32, u32), desktop: (u16, u16), mode: ScaleMode) -> Viewport;
  pub struct Renderer { /* device, queue, texture, pipeline */ }
  impl Renderer {
      pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, target_format: wgpu::TextureFormat) -> Self;
      pub fn upload(&mut self, snapshot: FrameSnapshot<'_>);   // recreate texture on size change, else write dirty rect
      pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, viewport: Viewport);
  }
  ```

- [ ] **Step 1: Failing tests.** Unit (`scale.rs`): `fit_letterboxes_wide_windows`, `fit_pillarboxes_tall_windows`, `stretch_fills_the_window`, `native_is_centred_and_unscaled`. Headless (`tests/headless.rs`): request an adapter with `force_fallback_adapter: true` (WARP on Windows, llvmpipe on Linux), render a known 4x4 framebuffer into an offscreen texture, read it back, compare pixels (`bgra_pixels_render_unchanged_at_native_size`, `partial_upload_changes_only_the_dirty_rect`). If no adapter is available on a CI runner, the test is skipped with a logged reason, never silently passed: it prints `SKIPPED: no wgpu adapter`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** One `Bgra8Unorm` texture sized to the desktop; `queue.write_texture` for the dirty rect only (rows taken from the snapshot with the right stride); a fullscreen-triangle pipeline that samples with linear filtering when scaled and nearest at native size; the shader sets alpha to 1.
- [ ] **Step 4:** Run `just test` on Windows and in WSL. Expected: pass (WSL on llvmpipe).
- [ ] **Step 5:** Commit: `feat: wgpu renderer with partial uploads and scaling`

---

### Task 6: The window

**Files:**
- Create: `crates/rmstsc-gui/src/{main.rs,app.rs}`

**Interfaces:**
- Consumes: `Supervisor`, `IronRdpEngine`, `InputHandle`, `SharedFramebuffer`, `InputTranslator`, `Renderer`.
- Produces: binary `rmstsc-gui <host> --user <name> [--domain] [--width] [--height] [--fullscreen] [--cert-sha256] [--scale native|fit|stretch] [--log-graphics]`, same security flags and exit codes as `rmstsc` where they apply.

- [ ] **Step 1: Failing tests** for the pure parts, in `app.rs`: `resize_requests_are_debounced` (a burst of window sizes within 200 ms produces one `Resize` with the last size), `resize_is_clamped_to_server_limits` (even width, 200 to 8192), `scale_factor_is_sent_as_percent`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** winit 0.30 `ApplicationHandler`. The session runs on a tokio runtime on another thread; its events reach the window through `EventLoopProxy` (`FrameReady` requests a redraw; `Connected`, `Reconnecting`, `Stopped` update state). Keyboard and mouse go through `InputTranslator` to `InputHandle`. Display follows mstsc (decided 2026-12-10): the session's resolution is fixed at connect (`--width`/`--height`, or the monitor's resolution with `--fullscreen`) and never changes with the window. `--scale native` (default, mstsc without smart sizing) shows the desktop 1:1; a window smaller than the session shows part of it, panned by the pointer until Task 7 adds scrollbars, and the window cannot grow past the session size. `--scale fit` is mstsc's smart sizing; Ctrl+Alt+S switches between the two while connected. No resize requests are sent: against the test VM every `SessionInput::Resize` made IronRDP reconnect, because the server offers no Display Control channel (mstsc cannot resize that session either), and IronRDP does not report whether Display Control is up (roadmap, "Open risks"). The debounce code and its tests stay in `resize.rs`, unused, for then. Cursor: map `PointerBitmap`, `PointerDefault`, `PointerHidden`, `PointerPosition` as IronRDP's viewer does (needs the adapter to forward pointer events: add them to `EngineEvent` in this task, droppable like frames). Fullscreen: toggle with Ctrl+Alt+Break as mstsc does (Ctrl+Alt+Enter as a fallback where Break is missing, such as laptop keyboards). Closing the window cancels the session and waits at most 5 s, as the CLI does.
- [ ] **Step 4:** Run `just test`, then run `just gui` against the test VM (see Task 10 for the checklist) and fix what is broken.
- [ ] **Step 5:** Commit: `feat: rmstsc-gui window with session, input, resize, cursor and fullscreen`

---

### Task 7: Reconnect banner and connection dialog (egui)

**Files:**
- Create: `crates/rmstsc-gui/src/{overlay.rs,dialog.rs}`; `crates/rmstsc-platform/src/{credentials.rs,fallback.rs,windows/credentials.rs}`; Modify: `app.rs`, `rmstsc-platform/src/lib.rs`, `Cargo.toml` of `rmstsc-gui` and `rmstsc-platform` (`keyring` moves from the GUI to the platform crate, as a Windows-only dependency)

**Interfaces:**
- Produces: `Overlay::show(ctx, &SessionStatus)`; `ConnectionDialog` returning `ConnectRequest { host, port, user, domain, cert_sha256, password: Secret, remember: bool }`;
  ```rust
  // rmstsc-platform/src/credentials.rs
  pub struct CredentialKey { pub host: String, pub port: u16, pub user: String }
  pub trait CredentialStore: Send + Sync {
      fn is_available(&self) -> bool;
      fn load(&self, key: &CredentialKey) -> anyhow::Result<Option<Secret>>;
      fn store(&self, key: &CredentialKey, password: &Secret) -> anyhow::Result<()>;
      fn forget(&self, key: &CredentialKey) -> anyhow::Result<()>;
  }
  pub fn credential_store() -> Box<dyn CredentialStore>; // Windows: keyring; elsewhere: fallback
  ```
  `Secret` moves from `rmstsc-session` to a small module both crates can use (or `rmstsc-platform` depends on `rmstsc-session` for it; pick the one without a dependency cycle).

- [ ] **Step 1: Failing tests:** `banner_text_for_each_status` (Connecting, Reconnecting attempt n with the next delay, Stopped with the plan 1 reason in plain words), `dialog_state_debug_hides_password`, `dialog_rejects_empty_host_and_user`, `password_is_not_stored_unless_remember_is_ticked`, `unticking_remember_forgets_the_stored_password`, `stored_password_prefills_the_dialog_for_the_same_host_and_user_only`, `wrong_password_is_forgotten_not_retried` (an authentication failure with a stored password removes it and shows the dialog again; it is never retried automatically), `remember_box_is_hidden_when_no_store_is_available` (dialog tests use an in-memory fake store). In `rmstsc-platform`: `fallback_credential_store_stores_nothing` (all platforms); `windows_store_round_trips_and_forgets` (Windows only, uses a unique test key and always deletes it).
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** egui drawn with egui-wgpu in the same render pass after the desktop. While reconnecting, the last picture stays visible, dimmed, with the banner on top; input is not sent. The dialog appears when `rmstsc-gui` starts without a host, or with a host but no stored password. The password field is masked, held only in a `Secret`, and kept in memory for the session because credential reconnects need it. The window reaches stored passwords only through `credential_store()`. The Windows module uses Credential Manager through `keyring`, keyed by `rmstsc:<host>:<port>` and user; the fallback stores nothing. Nothing is written to files or logs. Input to egui (dialog, banner buttons) is consumed before `InputTranslator` sees it.
- [ ] **Step 4:** Run `just test`; check by hand that the banner appears during the Wi-Fi drop of Task 10.
- [ ] **Step 5:** Commit: `feat: reconnect banner and connection dialog`

---

### Task 8: Clipboard and audio (Windows)

**Files:**
- Create: `crates/rmstsc-platform/src/{clipboard.rs,windows/clipboard.rs}`; Modify: `rmstsc-platform/src/{lib.rs,fallback.rs}`, `rmstsc-gui/src/main.rs`, `rmstsc-session/src/{input.rs,ironrdp_engine.rs}` (`Target` gains `sound: bool` and an optional clipboard backend factory)

**Interfaces:**
- Produces:
  ```rust
  // rmstsc-platform/src/clipboard.rs
  pub trait ClipboardAdapter {
      fn is_available(&self) -> bool;
      /// A backend factory for one RdpClient; `proxy` forwards clipboard messages into the session.
      fn backend_factory(&self, proxy: Box<dyn ClipboardMessageProxy>) -> Option<Box<dyn CliprdrBackendFactory + Send>>;
  }
  /// Must be called on the main thread before the event loop starts.
  pub fn clipboard() -> anyhow::Result<Box<dyn ClipboardAdapter>>; // Windows: OLE + WinClipboard; elsewhere: fallback (None)
  ```
  The engine attaches the factory to every `RdpClient` it creates; with `None` the session runs without clipboard.

- [ ] **Step 1: Failing tests:** `fallback_clipboard_is_unavailable_and_returns_no_factory` (all platforms), `windows_clipboard_initializes_ole_once` (Windows only; a second `clipboard()` call reuses it), `engine_enables_sound_when_asked` and `engine_attaches_a_clipboard_factory_when_given_one` (config inspection, as plan 1's `engine_defaults_*` tests do), `sound_and_clipboard_are_on_by_default_in_the_gui_args`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** In the Windows module: `OleInitialize` once, with a `// SAFETY:` comment, then `WinClipboard::with_file_transfer`. The proxy forwards through `InputHandle` as `SessionInput::Clipboard` (add the variant), so it follows the current engine run across reconnects. Sound: `with_sound(true)` (portable through IronRDP; it stays off on Linux in this plan only because it is not verified there). The window calls `rmstsc_platform::clipboard()` and never touches `WinClipboard` or OLE itself.
- [ ] **Step 4:** Run `just test`; check by hand in Task 10 (text both ways, an image, audio playback).
- [ ] **Step 5:** Commit: `feat: clipboard and audio on Windows`

**Done 2026-12-10, with these changes to the steps above:**
- IronRDP's `WinClipboard` initialises OLE itself, so the platform crate needs no `unsafe` code
  here. It must be created on a thread that pumps window messages: the winit thread. Without a
  factory IronRDP would build its own on the session thread, which pumps none, so local copies
  would never reach the server; the engine therefore turns clipboard redirection off when it is
  given no factory (the CLI).
- `rmstsc_platform::clipboard(proxy)` takes the proxy at creation (the `WinClipboard` needs it
  then). One factory serves every engine run of a session (`rmstsc_session::ClipboardFactory`).
- The proxy sends straight into the running session's input, not through the event loop: on a
  local paste the backend requests the data and blocks the window's thread until it arrives.
- Audio was already on in IronRDP by default; `Target.sound` now sets it explicitly (GUI on, CLI
  off). The GUI has `--no-sound` and `--no-clipboard`.
- IronRDP, like mstsc, ignores local clipboard changes while the session window is active (it
  takes them for remote copies); copy in another program, then switch to the session.
- Checked on the test VM: text both ways, an image from local to remote. Still to check by hand
  in Task 10: audio playback, file copy, image from remote to local.

---

### Task 9: System keys on Windows, fullscreen only (Decision 2)

**Files:**
- Create: `crates/rmstsc-platform/src/{system_keys.rs,windows/keyboard_hook.rs}`; Modify: `rmstsc-platform/src/{lib.rs,fallback.rs}`, `rmstsc-gui/src/app.rs`

**Interfaces:**
- Produces:
  ```rust
  // rmstsc-platform/src/system_keys.rs
  pub struct CaptureState { pub focused: bool, pub fullscreen: bool }
  /// Pure policy, shared by every OS module: capture only when focused and fullscreen (Decision 2).
  pub fn should_capture(state: CaptureState) -> bool;
  pub trait SystemKeyCapture {
      fn is_available(&self) -> bool;
      /// Called by the window whenever focus or fullscreen changes.
      fn set_state(&self, state: CaptureState);
  }
  /// Captured keys are delivered to `sink` as (winit KeyCode, pressed); they do not reach the local OS.
  pub fn system_key_capture(sink: Box<dyn Fn(KeyCode, bool) + Send>) -> anyhow::Result<Box<dyn SystemKeyCapture>>;
  // Windows: WH_KEYBOARD_LL hook, uninstalled on drop. Elsewhere: fallback, keys stay local.
  ```

- [ ] **Step 1: Failing tests** for the pure policy (all platforms): `system_keys_are_captured_when_focused_and_fullscreen`, `system_keys_stay_local_in_a_normal_window`, `system_keys_stay_local_when_unfocused`, `ctrl_alt_del_is_never_captured` (it cannot be; the test documents that it is not attempted), `fallback_capture_is_unavailable_and_never_calls_the_sink`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement** the Windows module: the hook (`SetWindowsHookExW(WH_KEYBOARD_LL)`, `CallNextHookEx`, `UnhookWindowsHookEx`), each call with a `// SAFETY:` comment, translating virtual-key codes to winit `KeyCode` so no Windows type leaves the module. The hook callback only checks `should_capture` and posts to the sink; it never blocks (Windows removes hooks that take longer than the system timeout). The window calls `rmstsc_platform::system_key_capture()` and `set_state()`; it has no Windows-specific code.
- [ ] **Step 4:** Run `just test`; check by hand in Task 10.
- [ ] **Step 5:** Commit: `feat: forward Windows system keys to the remote session`

**Done 2026-12-10, with these findings:**
- The hook runs on its own thread with its own message loop, and is installed again each time
  capture starts. Windows asks the newest low-level hook first, and other programs' hooks can keep
  keys from older ones; mstsc re-arms its hook on focus for the same reason (seen by decompiling
  `mstscax.dll` on an x64 machine: `WH_KEYBOARD_LL`, global, callback gated on focus).
- winit registers the process for raw keyboard input by default (device events). While such a
  process is in front, Windows did not call low-level keyboard hooks reliably: the Windows key and
  Alt+Tab reached the laptop. `listen_device_events(DeviceEvents::Never)` fixes it; we use no
  device events. mstsc registers raw input for the mouse only.
- Captured combinations: the Windows keys, Alt+Tab, Alt+Esc, Alt+Space, Alt+F4, Ctrl+Esc
  (`is_system_combo`). Ctrl+Alt+Del cannot be captured; a "send Ctrl+Alt+Del" command is not built.
- Checked by the user on the Snapdragon laptop: in full screen both the Windows key and Alt+Tab
  act on the VM only.

---

### Task 10: Verification on Windows

**Files:**
- Modify: `docs/verification.md` (results), `README.md` (how to run `rmstsc-gui`) — wording to be approved by the user before committing.

- [ ] **Step 1:** `just check`, `just test`, `just e2e` on Windows ARM64 (Snapdragon laptop) and in CI on x64. Expected: all green.
- [ ] **Step 2:** `cargo build --release -p rmstsc-gui`; confirm the exe is native ARM64 (PE machine `0xAA64`).
- [ ] **Step 3: Manual checklist against the test VM** (the user types the password into the dialog; never into chat or a command line):
  1. Connects; picture correct (colours, no tearing at native scale).
  2. Typing in Notepad: letters, digits, symbols, AltGr characters, arrows, Home/End, Delete.
  3. Mouse: move, left/right/middle click, double click, drag, wheel.
  4. Window size and scaling: native 1:1 by default; a smaller window pans with the pointer; the window cannot grow past the session size; Ctrl+Alt+S switches to smart sizing and back; `--fullscreen` uses the monitor's resolution. The session is never reconnected by any of this.
  5. Fullscreen toggle and back; DPI change when the window moves between monitors (if a second monitor is available).
  6. Clipboard: text local→remote and remote→local; an image.
  7. Audio: play a sound on the VM; it is heard locally.
  8. System keys: in fullscreen the Windows key opens the remote Start menu and Alt+Tab switches remote windows; in a normal window both act locally.
  9. Hold Alt, switch to another local window with the mouse, come back: no stuck Alt on the remote side.
  10. Wi-Fi off for 75 s (scripted as in plan 1): banner appears, window stays responsive, session returns, picture is correct, no stuck keys; `outages_ms` has one entry.
  11. Close the window: exits within 5 s.
  12. Password: connect with "Remember password" ticked, close, start again: no prompt; untick it: the entry is gone from Credential Manager (`cmdkey /list`).
- [ ] **Step 4:** Record results (pass, fail, notes) in `docs/verification.md` after the user approves the text.
- [ ] **Step 5:** Commit: `docs: windowed client verified on Windows`

---

## Decisions (answered by the user, 2026-12-09)

1. **Password in the window:** a password field in the connection dialog, held only in a `Secret`, plus an optional "Remember password" stored per host and user in Windows Credential Manager (Task 7). The CLI keeps `RMSTSC_PASSWORD`.
2. **System keys:** sent to the remote side only while the window is focused and fullscreen, as mstsc does by default (Task 9).
3. **Platforms in this plan:** Windows first. Linux is in CI (build, unit and end-to-end tests, release binary as an artifact) and is worked on after the Windows work. macOS is not part of this plan.
4. **Windows ARM64 in CI:** use GitHub's hosted Windows ARM64 runner if this private repository can; otherwise ARM64 is verified on the Snapdragon laptop (Task 1, Task 10).
