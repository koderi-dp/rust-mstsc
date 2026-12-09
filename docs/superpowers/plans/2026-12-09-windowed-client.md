# Windowed Client Implementation Plan (plan 2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

> **Status: ready (2026-12-09).** The four open decisions were answered by the user on 2026-12-09; see "Decisions" at the end.

**Goal:** A windowed RDP client that a person can use every day on Windows (x64 and ARM64): it shows the remote desktop, sends keyboard and mouse, resizes the remote desktop with the window, shares the clipboard, plays audio, and keeps the session through link drops with a visible reconnect banner. It is built on the plan 1 core, so every resilience property of plan 1 still holds.

**Platform focus:** Windows is the platform that is built, tested and verified by hand in this plan. Linux is built and tested (unit and end-to-end) in CI (GitHub Actions) and in WSL, so it does not break while Windows is the focus; Linux features (clipboard, audio, manual checks) come after the Windows work. No GPU-accelerated Linux is available (see `docs/verification.md`, WSLg renders with `llvmpipe`). macOS is not part of this plan.

**Architecture:** The plan 1 supervisor keeps owning the connection. Two things are added to the session layer: an input path that survives reconnects, and a shared framebuffer that never loses a dirty region. A new pure crate translates winit keyboard and mouse events into RDP input. A new renderer crate uploads the framebuffer into a wgpu texture and draws it scaled, with egui on top for the reconnect banner and the connection dialog. A new window binary ties them together. Windows-only code that needs `unsafe` (OLE initialisation for the clipboard, the low-level keyboard hook) lives in one platform crate. Decoding stays on the CPU (IronRDP's default); zero-copy GPU decode is plan 3.

**Tech Stack:** Rust 1.94.1, IronRDP at `5f0c63d7db4e93ec759afaef003a968358e7eec2` (features `rustls`, `clipboard`, `sound`), `ironrdp-input` (same commit), winit 0.30.13, wgpu 29.0.4, egui / egui-wgpu / egui-winit 0.35.0, `keyring` 4.2.0 (feature `windows-native-keyring-store`, Rust 1.88+), `windows` crate (platform crate only), tokio, tracing, just, GitHub Actions.

**Spec and references:** `docs/05-roadmap.md` (plan 2), `docs/03-mstsc-gpu-pipeline.md` (section 3, present resilience), IronRDP's own viewer at the pinned commit (`crates/ironrdp-viewer`: `keymap.rs`, `clipboard.rs`, `app.rs`, `main.rs`), which uses the same winit version and shows how IronRDP expects input, cursor, clipboard and resize to be wired.

## Facts checked while writing this plan (2026-12-09)

- egui 0.38 needs Rust 1.95; the toolchain is pinned to 1.94.1 to match IronRDP, so egui is 0.35.0. In a throwaway project, egui 0.35 resolves to wgpu 29.0.4 and winit 0.30.13.
- IronRDP delivers pixels as packed `0x00RRGGBB` `u32` (`RdpOutputEvent::Image`, and `DesktopUpdate` when the client is built with `RdpClient::with_desktop_updates()`). On little-endian hardware those bytes are B, G, R, 0: a `Bgra8Unorm` texture with alpha ignored.
- `DesktopUpdate` carries only a dirty region. The plan 1 adapter drops frames when the channel is full (`offer_frame`); that is harmless for full snapshots but would corrupt the picture for regions. Task 3 exists for this reason.
- Input goes in as `RdpInputEvent` through `RdpClient::input_sender()`: `FastPath(...)` for keyboard and mouse, `Resize { width, height, scale_factor, physical_size }` for the desktop size, `Close`. `ironrdp-input::Database` keeps key and button state, turns `Operation`s into fast-path events, and `release_all()` lifts every held key.
- A new `RdpClient` (and input sender) is created for every engine run, so an input handle held by the window must outlive engine runs.
- Clipboard on Windows: `ironrdp_cliprdr_native::WinClipboard::with_file_transfer(proxy, true)` plus `RdpClient::with_cliprdr_backend_factory`. It needs `OleInitialize` on the main thread first, which is `unsafe`.
- Audio: the `sound` feature and `ConfigBuilder::with_sound(true)`; playback is done inside IronRDP.
- Windows key, Alt+Tab and Ctrl+Esc never reach a winit window; capturing them needs a low-level keyboard hook (`SetWindowsHookExW(WH_KEYBOARD_LL)`), which is `unsafe`.

## Global Constraints

- IronRDP stays pinned to `5f0c63d7db4e93ec759afaef003a968358e7eec2`. Add `ironrdp-input` and `ironrdp-cliprdr-native` to `[workspace.dependencies]` with the same `git` and `rev`.
- winit, wgpu and egui crates are pinned with `=` versions (`=0.30.13`, `=29.0.4`, `=0.35.0`). An upgrade is a deliberate task, because the toolchain pin limits what is compatible.
- `unsafe` is allowed only in `rmstsc-platform` (decided 2026-12-09, see `CLAUDE.md`). Every unsafe block has a `// SAFETY:` comment and is exercised by a test or, for the keyboard hook, by the manual checklist in Task 10. All other crates keep `unsafe_code = "forbid"`.
- Every crate builds and passes its tests on Windows (x64, ARM64) and Linux. Windows-only code is behind `cfg(windows)` with a stub elsewhere.
- The password rules of plan 1 stay: never in arguments, logs, metrics, `Debug` output or error text; never retried after an authentication failure. The window gets the password from its dialog and, if the user ticks "Remember password", from Windows Credential Manager (Decision 1); the CLI keeps `RMSTSC_PASSWORD`.
- The window thread never waits on the network. Session events reach it through winit's `EventLoopProxy`; input leaves it through a non-blocking channel.
- Held keys must never stick: all keys and buttons are released on focus loss, before every reconnect and on close.
- Fail with a failing test first for every behaviour that can be tested without a window or a person. Commit after every task with the message given in the task.

## Review Focus

1. **Stuck keys.** Alt held while the window loses focus, or while the link drops, must not stay pressed on the server. Tests: Task 2 (`input_releases_all_keys_after_reconnect`), Task 4 (`focus_loss_releases_everything`).
2. **Lost picture regions.** No dirty region may be dropped, however slow the window is. Test: Task 3 (`slow_consumer_still_sees_every_region`).
3. **UI thread blocking.** Rendering and input must keep working while the session is reconnecting. Manual check in Task 10 (window stays responsive with Wi-Fi off).
4. **Resize storms.** Dragging the window edge must not send hundreds of resize requests. Test: Task 6 (`resize_requests_are_debounced`).
5. **Password exposure** through the new dialog or new log lines. Test: Task 7 (`dialog_state_debug_hides_password`) and the existing CLI tests.
6. **`unsafe` scope.** Review every block in `rmstsc-platform`; nothing else may contain `unsafe`.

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
  rmstsc-platform/                  the only crate allowed `unsafe`
    src/lib.rs                      cfg-gated modules, no-op stubs elsewhere
    src/windows/ole.rs              OleInitialize guard for the clipboard
    src/windows/keyboard_hook.rs    WH_KEYBOARD_LL hook for system keys, fullscreen only (Decision 2)
  rmstsc-gui/                       the window binary `rmstsc-gui`
    src/main.rs                     args, logging, event loop
    src/app.rs                      winit ApplicationHandler: window, session wiring, cursor, fullscreen
    src/overlay.rs                  egui: reconnect banner, status
    src/dialog.rs                   egui: connection dialog with password field and "Remember password"
    src/credentials.rs              keyring wrapper: load / store / forget a password per host and user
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

- [ ] **Step 1:** Add to `[workspace.dependencies]`: `ironrdp-input` and `ironrdp-cliprdr-native` (git, same rev); `winit = "=0.30.13"`; `wgpu = "=29.0.4"`; `egui = "=0.35.0"`, `egui-wgpu = "=0.35.0"`, `egui-winit = "=0.35.0"`; `keyring = { version = "=4.2.0", default-features = false, features = ["windows-native-keyring-store"] }` (Windows target only); `windows` with the Win32 features the platform crate needs (`Win32_Foundation`, `Win32_System_Ole`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Input_KeyboardAndMouse`). Enable `clipboard` and `sound` on `ironrdp-client`.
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

- [ ] **Step 1: Failing tests.** In `tests/supervisor.rs`, a scripted fake engine records the input it receives: `input_reaches_the_current_engine_run` (send key events while connected, expect them in the run), `input_while_disconnected_is_discarded` (no queue of stale keystrokes is replayed into a new session), `input_releases_all_keys_after_reconnect` (the supervisor emits `SessionEvent::InputReset` before every `Connected` after the first, so the window clears its key state; and the first input of every run is a synchronize event carrying the current lock-key state). In `tests/e2e_input.rs`, extend the test server in `tests/support` to record received fast-path input; `keyboard_reaches_the_server` sends press/release of `A` and asserts the server saw both scancodes.
- [ ] **Step 2:** Run `just test` and the new e2e test. Expected: compile failure or failing assertions.
- [ ] **Step 3: Implement.** The supervisor owns the `InputSource` and lends it to each run. The IronRDP adapter forwards `SessionInput` to the run's `RdpInputSender` (`FastPath` as is; `Resize` with `physical_size: None`). Input that arrives between runs is discarded. Key state lives on the window side (`InputTranslator`, Task 4), so a held key cannot stick across a reconnect: every new connection starts with no keys held on the server, the window clears its own state on `InputReset`, and the adapter opens each run with `ironrdp_input::synchronize_event` for the lock keys. `ReleaseAll` from the window (focus loss, close) is sent as the key-up events the translator computes, while connected. The headless CLI passes an unused input source.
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
      pub fn set_viewport(&mut self, viewport: rmstsc_render::Viewport); // or a local copy of the struct
  }
  ```

- [ ] **Step 1: Failing tests:** `letters_digits_and_modifiers_map_to_set1_scancodes` (table-driven), `extended_keys_set_the_extended_flag` (arrows, right Ctrl/Alt, Insert/Delete/Home/End, numpad Enter), `pause_is_not_mapped` (as in IronRDP's viewer), `mouse_position_is_mapped_through_a_letterboxed_viewport`, `positions_outside_the_desktop_are_clamped`, `wheel_lines_and_pixels_become_rotations`, `focus_loss_releases_everything`, `repeated_press_is_sent_as_repeat_not_ignored`.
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
- Produces: binary `rmstsc-gui <host> --user <name> [--domain] [--cert-sha256] [--scale fit|stretch|native] [--log-graphics]`, same security flags and exit codes as `rmstsc` where they apply.

- [ ] **Step 1: Failing tests** for the pure parts, in `app.rs`: `resize_requests_are_debounced` (a burst of window sizes within 200 ms produces one `Resize` with the last size), `resize_is_clamped_to_server_limits` (even width, 200 to 8192), `scale_factor_is_sent_as_percent`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** winit 0.30 `ApplicationHandler`. The session runs on a tokio runtime on another thread; its events reach the window through `EventLoopProxy` (`FrameReady` requests a redraw; `Connected`, `Reconnecting`, `Stopped` update state). Keyboard and mouse go through `InputTranslator` to `InputHandle`. Window resize: debounce, then `SessionInput::Resize`. Cursor: map `PointerBitmap`, `PointerDefault`, `PointerHidden`, `PointerPosition` as IronRDP's viewer does (needs the adapter to forward pointer events: add them to `EngineEvent` in this task, droppable like frames). Fullscreen: toggle with Ctrl+Alt+Break as mstsc does (Ctrl+Alt+Enter as a fallback where Break is missing, such as laptop keyboards). Closing the window cancels the session and waits at most 5 s, as the CLI does.
- [ ] **Step 4:** Run `just test`, then run `just gui` against the test VM (see Task 10 for the checklist) and fix what is broken.
- [ ] **Step 5:** Commit: `feat: rmstsc-gui window with session, input, resize, cursor and fullscreen`

---

### Task 7: Reconnect banner and connection dialog (egui)

**Files:**
- Create: `crates/rmstsc-gui/src/{overlay.rs,dialog.rs,credentials.rs}`; Modify: `app.rs`

**Interfaces:**
- Produces: `Overlay::show(ctx, &SessionStatus)`; `ConnectionDialog` returning `ConnectRequest { host, port, user, domain, cert_sha256, password: Secret, remember: bool }`; `credentials::{load, store, forget}(host, user)` over a `CredentialStore` trait (keyring on Windows, an in-memory fake in tests, a no-op store on Linux in this plan).

- [ ] **Step 1: Failing tests:** `banner_text_for_each_status` (Connecting, Reconnecting attempt n with the next delay, Stopped with the plan 1 reason in plain words), `dialog_state_debug_hides_password`, `dialog_rejects_empty_host_and_user`, `password_is_not_stored_unless_remember_is_ticked`, `unticking_remember_forgets_the_stored_password`, `stored_password_prefills_the_dialog_for_the_same_host_and_user_only`, `wrong_password_is_forgotten_not_retried` (an authentication failure with a stored password removes it and shows the dialog again; it is never retried automatically).
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** egui drawn with egui-wgpu in the same render pass after the desktop. While reconnecting, the last picture stays visible, dimmed, with the banner on top; input is not sent. The dialog appears when `rmstsc-gui` starts without a host, or with a host but no stored password. The password field is masked, held only in a `Secret`, and kept in memory for the session because credential reconnects need it. Stored passwords use Windows Credential Manager through `keyring`, keyed by `rmstsc:<host>:<port>` and user; nothing is written to files or logs. Input to egui (dialog, banner buttons) is consumed before `InputTranslator` sees it.
- [ ] **Step 4:** Run `just test`; check by hand that the banner appears during the Wi-Fi drop of Task 10.
- [ ] **Step 5:** Commit: `feat: reconnect banner and connection dialog`

---

### Task 8: Clipboard and audio (Windows)

**Files:**
- Create: `crates/rmstsc-platform/src/{lib.rs,windows/mod.rs,windows/ole.rs}`; Modify: `rmstsc-gui/src/main.rs`, `rmstsc-session/src/ironrdp_engine.rs` (`Target` gains `clipboard: bool`, `sound: bool`)

**Interfaces:**
- Produces: `rmstsc_platform::ole::OleGuard::initialize() -> anyhow::Result<OleGuard>` (Windows; a no-op type elsewhere). The engine attaches `WinClipboard`'s backend factory to every `RdpClient` it creates.

- [ ] **Step 1: Failing tests:** `ole_guard_initializes_once_per_thread` (Windows only), `engine_enables_sound_and_clipboard_when_asked` (config inspection, as plan 1's `engine_defaults_*` tests do), `sound_and_clipboard_are_on_by_default_in_the_gui_args`.
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement.** `OleInitialize` on the main thread before the event loop, with a `// SAFETY:` comment. Create `WinClipboard` once per process with a proxy that forwards to the current run's input sender (through `InputHandle`, as `SessionInput::Clipboard`; add the variant). Sound: `with_sound(true)`. On Linux, clipboard and sound stay off in this plan (they follow after the Windows work).
- [ ] **Step 4:** Run `just test`; check by hand in Task 10 (text both ways, an image, audio playback).
- [ ] **Step 5:** Commit: `feat: clipboard and audio on Windows`

---

### Task 9: System keys on Windows, fullscreen only (Decision 2)

**Files:**
- Create: `crates/rmstsc-platform/src/windows/keyboard_hook.rs`; Modify: `rmstsc-gui/src/app.rs`

**Interfaces:**
- Produces: `KeyboardHook::install(sink: impl Fn(KeyCode, bool) -> bool + Send + 'static) -> anyhow::Result<KeyboardHook>`; the hook swallows a key only when `sink` returns `true`, which it does only while the client window is focused and fullscreen (mstsc's default). In a normal window the keys stay local. Uninstalled on drop.

- [ ] **Step 1: Failing tests** for the pure policy: `system_keys_are_captured_when_focused_and_fullscreen`, `system_keys_stay_local_in_a_normal_window`, `system_keys_stay_local_when_unfocused`, `ctrl_alt_del_is_never_captured` (it cannot be; the test documents that it is not attempted).
- [ ] **Step 2:** Run; expected failures.
- [ ] **Step 3: Implement** the hook (`SetWindowsHookExW(WH_KEYBOARD_LL)`, `CallNextHookEx`, `UnhookWindowsHookEx`), each call with a `// SAFETY:` comment. The hook callback only posts to a channel; it never blocks (Windows removes hooks that take longer than the system timeout).
- [ ] **Step 4:** Run `just test`; check by hand in Task 10.
- [ ] **Step 5:** Commit: `feat: forward Windows system keys to the remote session`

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
  4. Window resize: remote desktop follows after the drag ends; scaling while dragging.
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
