# Standalone Server Implementation Plan (plan 5)

> **Status: accepted (2026-12-11), task 1 in progress.** The decisions at the end were made by
> the user on 2026-12-11.

**Goal:** A Windows program, `rmstsc-server`, that shares the desktop of the session it runs in
over RDP: our client (and mstsc) connects to it, sees the screen as H.264 encoded on the GPU,
types and clicks, shares the clipboard and hears the sound. It is judged by the same numbers as
the client: 60 frames per second and a 3 to 5 ms round trip on the local network.

**What it is not** (plan 6): it does not replace Windows' own Remote Desktop service. It runs as
an ordinary program inside a logged-in session, so it cannot show the logon screen, the lock
screen or a UAC prompt on the secure desktop, and it cannot start a session for a user who is not
logged in.

## Facts checked while writing this plan (2026-12-11, IronRDP fork at `015d3fe6`)

What `ironrdp-server` already does, so we only connect it:

- The server loop, TLS and CredSSP (`RdpServer::builder()`, `with_tls`, `with_hybrid`), fixed
  credential lists or Windows' own account check (`CredsspBackend::Windows`), a
  `CredentialValidator` hook, and one session at a time with a policy for a second client
  (`Queue`, `Reject`, `Preempt`).
- The graphics pipeline server (`ironrdp-egfx`, `GraphicsPipelineServer`): surfaces, AVC420 and
  AVC444 frames, frame acknowledgement with back-pressure (3 frames in flight by default),
  bandwidth and round-trip measurements (`AutoDetectHandles`).
- The UDP side channel on the server side (`with_udp_transport`), which carries the graphics.
- Display resize (`request_layout`, `DisplayUpdate::Resize`), pointer shapes, the reconnect cookie
  (`with_auto_reconnect_cookie`), heartbeat.
- Clipboard including files, with a Windows backend (`WinClipboard`) already used server-side by
  IronRDP's own `ironrdp-termsrv`.
- The sound channel with PCM and ADPCM codecs.

What does not exist anywhere in IronRDP and is this plan's work:

- **Screen capture for the pipeline.** The only capture is GDI `BitBlt` in `ironrdp-termsrv`. No
  DXGI Desktop Duplication, no Windows.Graphics.Capture.
- **A Media Foundation H.264 encoder for the pipeline.** The pipeline takes H.264 that is already
  encoded (`try_send_avc420_frame` and the AVC444 variants). The only encoder behind its
  `H264Encoder` trait is OpenH264 (CPU). The trait takes RGBA pixels in memory; there is no
  variant for a GPU texture. Media Foundation's software encoder is used in the camera crate and
  in test helpers, never a hardware one.
- **Sound capture.** No WASAPI loopback.
- **Glue the embedder owns:** creating surfaces, resizing the pipeline after a display resize,
  answering redraw requests, and handing encoded frames to the channel.

Other facts that shape the plan:

- Input can be injected with `SendInput`; `ironrdp-termsrv` shows the scancode, Unicode and mouse
  cases.
- The server does not compress its output with RDP bulk compression; the graphics pipeline uses
  its own compression and leaves H.264 alone.
- An IPv6 listener on Windows accepts IPv6 clients only; IPv4 needs its own listener.
- Port 3389 belongs to Windows' Remote Desktop service where that is enabled.

## Global constraints

- The rules of plans 1 to 4 hold. A password never reaches arguments, logs, metrics or debug
  output; the server reads its own from an environment variable or checks Windows accounts.
- `unsafe` only in `rmstsc-platform` (capture, input injection, sound capture) and in the fork's
  native crate (the encoder), each block with a `// SAFETY:` comment and a test.
- The server is Windows-only, but the workspace must still build and pass its tests on Linux: the
  server crate compiles to a stub or is excluded there.
- IronRDP stays pinned by commit. A fork change is small, pluggable and proposable upstream.
- No new CI jobs. Tests first; no test weakened.
- A server listens for strangers. It must not be reachable without authentication and encryption,
  and repeated failed logons must be slowed down.
- The server's core is OS-agnostic (decided 2026-12-12): `rmstsc-server` names no OS types.
  Capture, input, account check, display power, clipboard, sound and the encoder are reached
  through interfaces, implemented for Windows in `rmstsc-platform` (the encoder in the fork's
  native crate), so that a Linux server (PipeWire and the portals, PAM, VA-API or Vulkan Video) is
  a set of new implementations. Only Windows is implemented and tested in this plan.
  - Cleanup done 2026-12-12: the server reaches the screen through `ScreenAccess` and the
    platform's `ScreenCapture` (no DXGI names), input through `InputSink` (the platform's
    `Injector`, or a fake via `ServerConfig::injected_input`), and the account check through
    `SessionLogon` (`Authentication::SessionUser`); the CredSSP provider, `LogonUserW`, the
    account's name and the data directory come from `rmstsc_platform` (`logon`,
    `local_data_dir`). A captured frame's picture is a neutral `GpuFrame` whose Direct3D 11
    texture only a Windows-only accessor reaches, and `CaptureError`'s cases read as conditions
    (`Refused`, `Lost`, `ModeNotCapturable`, `Busy`, `SessionInactive`), Windows causes as detail.
    Still Windows-shaped: the neutral types carry what DXGI gives (`OutputInfo`'s virtual-desktop
    rectangle, `PointerShapeKind`'s three DXGI formats, `Refusal`'s secure desktop), the messages
    of `Refused` and `Lost` name Windows and duplication, `ScreenAccess::open()` assumes capture
    starts without a consent step (see "Later"), `Os { code }` is an HRESULT on Windows, and one
    validator test is `cfg(windows)` because only Windows can check a password.

## Task 1: A server our client can connect to (no capture yet)

**New crate:** `crates/rmstsc-server` (library plus binary).

- [x] `rmstsc-server` on `ironrdp-server`: TLS with CredSSP, a self-signed certificate created on
  first run and kept (its fingerprint printed, so the client's prompt can be checked against it),
  the listening address and port from options, credentials as decided (decision 2).
- [x] The display is a moving test pattern sent as bitmap updates; input is logged without its
  content.
- [x] End-to-end test: our supervisor connects to it, receives frames, and reconnects with the
  cookie after the test proxy (`rmstsc-chaos`) cuts the link. A wrong password is refused and not
  retried.
- [x] Failed logons are rate-limited (a growing delay per source address); test.
- [x] Hand check: `rmstsc-gui` connects and shows the pattern (done 2026-12-11, with the first
  logon by a real Windows account). mstsc ended with protocol error 0xd06 right after the first
  picture: the server's bitmap header gave the scan width in pixels, mstsc requires bytes (fixed
  in the fork, 2026-12-12). mstsc now connects to `nuck10` and shows the real screen.

## Task 2: Screen capture and input

**Files:** `crates/rmstsc-platform/src/capture.rs` and `windows/capture.rs`,
`inject.rs` and `windows/inject.rs`; `crates/rmstsc-server`.

- [x] DXGI Desktop Duplication: frames as D3D11 textures with their dirty and move rectangles and
  the pointer shape and position. Recovers from `DXGI_ERROR_ACCESS_LOST` (mode change, lock
  screen, secure desktop) by duplicating again.
- [x] First use: copy changed rectangles to memory and send them as bitmap updates, so the server
  is usable before H.264 exists. Pointer shapes go as pointer updates, not in the picture.
- [x] Input with `SendInput`: scancodes with the extended flag, Unicode, mouse moves in absolute
  coordinates, buttons and wheel. Keys held when the client disconnects are released.
- [x] Tests: the capture test duplicates the test machine's screen where one exists and is skipped
  where none does; injection is tested against a window the test owns, never system-wide (see
  `CLAUDE.md`: no Escape, no keys to whatever is in front).
- [x] Hand check: control `nuck10` from the laptop. Done 2026-12-12 with `rmstsc-gui`: the real
  desktop (2560x1600) arrives, keyboard and mouse act on it. The server ran in Administrator's
  session moved to the console with `tscon` (the machine has no keyboard); started inside an RDP
  session it exited with code 1, cause not looked at. Not checked: lock screen, UAC prompt, mode
  change, more than one monitor.
- [x] Fix (2026-12-12): started while `nuck10`'s display was asleep, the server exited
  (`E_ACCESSDENIED` from `DuplicateOutput`). A reason that can pass (refused, lost, mode not
  duplicable now, too many captures, session disconnected) no longer stops the start: the server
  says why in one line and each session tries again every second. The refusal names what could
  be found out (console display state, input desktop) and claims nothing else. While a client is
  connected a power request keeps the display and system on; the session's start wakes a display
  that is not on with a one-pixel move and back (again every 10 s while capture fails). Still
  fatal: no display, not interactive, rotated, unexplained OS errors. Checked on `nuck10`
  2026-12-12: started with the display off, the server said so; a client's session started
  capture 0.8 s after it began.

## Task 3: H.264 over the graphics pipeline, encoded on the CPU first

The purpose is to get the pipeline glue right with an encoder that already exists.

- [x] A graphics handler: surface created and mapped when the client is ready, recreated after a
  resize, a full frame on a redraw request. (`crates/rmstsc-server/src/gfx.rs`: the pipeline is
  confirmed only for a client that takes AVC420 and a desktop OpenH264 can encode, so every other
  client stays on bitmaps; a client that resets its pipeline gets a new surface and a key frame.)
- [x] Frames encoded with OpenH264 from captured pixels, sent as AVC420 with the dirty rectangles
  as regions. A client without the pipeline keeps the bitmap path of task 2. (`h264.rs`: the
  encoder behind an OS-neutral `ScreenEncoder` trait; BT.709 full range as MS-RDPEGFX 3.3.8.3.1
  and our client use; surface at the desktop's size, picture coded at whole macroblocks with
  repeated edges, e.g. 2880 x 1808 for 2880 x 1800. OpenH264 is built from its bundled sources
  with MSVC's compiler, no assembly without NASM, and with no patent licence from Cisco.
  `--no-h264` on the server turns the pipeline off.)
- [x] Pacing: no frame is encoded while the acknowledgement window is full; the newest screen
  content wins and stale frames are never queued. (The capture thread does not take a frame while
  the window is full, so the OS adds up what changed; encoding runs on that thread.)
- [x] Sharp text: after motion stops, the still areas are sent again at high quality (the Windows
  host does the same in stages, plan 3 task 5). (`refine.rs`: 64-pixel tiles, still after 300 ms
  each, so motion elsewhere does not hold them back; two steps, motion QP at most 34, sharp at most
  18, each change of step a key frame, because OpenH264 fixes its QP bounds when it starts and
  does not refine an unchanged picture by itself.)
- [x] End-to-end test with our client's decoder: the decoded picture matches the test pattern
  within a tolerance, and a full acknowledgement window stops submissions. (Windows only: our
  client decodes H.264 with Media Foundation and has no decoder elsewhere. Mean error 0.2 while
  the bar moves; the 1-pixel stripes go from 2 to 3 while moving to 0.6 after the sharp pass.
  With the client's acknowledgements held back by `rmstsc-chaos`, submissions stop at 3
  unacknowledged frames and resume after.)
- Measured 2026-12-12 on the Snapdragon laptop, release build, its own screen as content, on
  mains power (battery about 5% slower): OpenH264 per whole frame at 2560 x 1600 about 71 ms for a
  key frame (250 KB at motion quality, 410 KB sharp) and 43 to 55 ms for a typed word or a scroll;
  at 1920 x 1080 about 36 ms and 23 to 31 ms; conversion to I420 4 ms and 2 ms. So about 14 to 23
  frames per second on the CPU without assembly, against the goal of 60: task 4.
- Fixed 2026-12-12: a blinking text cursor on an otherwise still desktop (`nuck10`, 2560 x 1600)
  cost a motion key frame per blink and a sharp one 300 ms later (124 s: 486 frames, 451 key
  frames, 71 KiB and 99 ms each on average). Rule now (`refine::Policy`): changes enter the motion
  step only when a quarter of the desktop's 16-pixel blocks changed within 300 ms, no frame
  counting for more than half of that (so one large change, a window opening, is sent sharp too);
  everything else goes at once in the step the stream is in, as an ordinary frame, so sharp on a
  still picture. In the motion step the sharp pass waits until less than a sixteenth changed
  within 300 ms (the gap is the hysteresis), at most 1 s after an area became due; a key frame
  that is needed anyway (start, redraw) is sharp unless the screen is moving. Measured on the
  laptop (release, 2560 x 1600 of its own screen, `small_change_cost`): an ordinary sharp frame
  takes 31 ms and 1.7 KB for a 2 x 20 cursor, 32 ms and 2.8 KB for a 200 x 40 clock, 60 to 77 ms
  and 18 to 27 KB for a 400 x 300 tooltip, 96 ms and 63 KB for a quarter of the screen, against
  66 ms and 195 KB for a motion key frame plus 67 ms and 320 KB for the sharp key frame after it;
  a motion frame of the same area is about half the bytes and not faster. End-to-end test: 10
  blinks after the first picture are 10 sharp frames, no key frame, 675 bytes in all (before: 20
  frames, 18 key frames, 34 KB). Entering and leaving the motion step still costs a key frame
  each until task 4.
- [ ] Hand check with `rmstsc-gui` against `nuck10`: H.264 in the info panel, text sharp after
  motion. Also mstsc, which now gets H.264 too (it takes AVC420), and the server's `--no-h264`.
- Fixed 2026-12-12: our client with `--no-h264` still got H.264 from this server. It advertised
  IronRDP's default capability sets, which IronRDP keeps whenever a decoder is configured (always
  on Windows); none of them says AVC is disabled, so the server rightly took AVC420 (a Windows host
  sends H.264 only to `AVC_THIN_CLIENT` sets, so it never did). The client now advertises those
  sets with `AVC_DISABLED` (10.1 left out, no AVC420 in 8.1); end-to-end test
  `a_client_that_does_not_ask_for_h264_gets_bitmaps`.

## Task 4: Hardware encode without copying the frame

**Fork:** `ironrdp-egfx-native` gets a Media Foundation H.264 encoder next to its decoder, and
`ironrdp-egfx` an encoder input that is a D3D11 texture.

- [ ] Hardware encoder found with `MFTEnumEx` on the capture's adapter, software encoder as the
  fallback. Low-latency mode, no B-frames, in-band parameter sets, a key frame on request,
  bitrate and quality set per frame.
- [ ] The captured texture goes to the encoder on the GPU (colour conversion to NV12 with the
  video processor); nothing is read back to memory on this path.
- [ ] Gradual refresh instead of large key frames (intra refresh), where the encoder offers it
  (`CODECAPI_AVEncVideoIntraRefreshMode` or the vendor's equivalent): a key frame then goes out
  only at the start and on a request. Checked per encoder; without it, key frames stay on request
  only. Measured: the largest frame and the stall it causes, with and without.
- [ ] Rate control from the client's acknowledgements and the measured bandwidth and round trip.
- [ ] AVC444 for exact colour in text: decided from measurements (decision 4). The Windows host
  sent AVC444 to our client in every measurement of plan 3.
- [ ] Measured with the server in the test VM: encode time per frame, frames per second end to end with
  `rmstsc-gui` as the client, compared with the Windows host's numbers in `verification.md`.
- [x] The GPU frame handle is an OS-specific type inside a neutral wrapper (a D3D11 texture on
  Windows; a DMA-BUF would be the Linux one), so the pipeline code above capture and encode never
  names Direct3D. The capture error type keeps OS-neutral cases; Windows-only causes are detail
  inside them. (Done 2026-12-12 ahead of the encoder: `capture::GpuFrame` from `Frame::gpu()`,
  its texture through the Windows-only `GpuFrame::d3d11_texture()`; see "Global constraints".)

## Task 5: Clipboard and sound

- [ ] Clipboard through IronRDP's `WinClipboard` on the server side: text, images and files in
  both directions.
- [ ] Sound: WASAPI loopback capture of the default output device in `rmstsc-platform`, sent over
  the sound channel. Codec decided from what our client and mstsc accept (PCM is the safe start).
- [ ] No sound capture while no client is connected.

Clipboard and sound capture go behind the same kind of interface as capture and the encoder (see
"Global constraints"), implemented for Windows only in this plan.

## Task 6: Transport and resilience

- [ ] The UDP side channel on (`with_udp_transport`), with our client's concurrent setup from
  plan 3; a client without UDP stays on TCP.
- [ ] Reconnect cookie on, so a dropped link resumes without the password; test with
  `rmstsc-chaos`, including a server that is restarted (the cookie must then fail and the client
  must ask for the password once, not retry).
- [ ] Heartbeat and TCP keepalive on the server's sockets, so the server also notices a dead
  client within about 15 s and frees the session.
- [ ] Resize: the client's window size is either followed by changing the display mode or refused
  (decision 5).

## Task 7: Verification and docs

- [ ] `docs/reference.md`: running the server, its options, the firewall rule it needs, what it
  cannot show.
- [ ] `docs/verification.md`: what was run where.
- [ ] `README.md`, `CLAUDE.md`, the roadmap.

## Open risks

- **Hardware encoders differ per vendor.** Only the Snapdragon laptop is available; plan 3 found a
  decoder defect on it with one stream. The software encoder stays as the fallback.
- **Desktop Duplication stops at the secure desktop** (UAC prompt, lock screen, Ctrl+Alt+Del). The
  client then sees a frozen or black picture until it ends. Only plan 6 removes this.
- **One machine for both ends.** With client and server on the same laptop the GPU does both
  jobs and the network is loopback, so the numbers are not those of two machines. The VM can be
  the client's host only if it has a second display path; see decision 6.
- **A listening server is an attack surface** the client never was. It needs its own review
  before anyone runs it on a network that is not their own.

## Later

- A Linux server needs a consent/session step before capture and input (the ScreenCast and
  RemoteDesktop portals); `ScreenAccess::open()` assumes capture can simply start. Not designed
  yet.

## Decisions (the user, 2026-12-11)

1. **Where the encoder lives.** In the fork's `ironrdp-egfx-native`, beside the decoder, so it can
   be proposed upstream.
2. **Who may connect.** Windows accounts, checked by Windows itself (`CredsspBackend::Windows`),
   restricted to the user whose session is shared. Fixed credentials exist only for the tests.
3. **Port and address.** Port 3390, because 3389 belongs to Windows' own service, and all
   addresses of private networks; the user adds the firewall rule.
4. **AVC444 or AVC420.** AVC420 first, AVC444 after measuring what it costs on the encoder.
5. **Resize.** The server keeps the display's resolution and the client scales; changing the
   display mode of a machine someone may be sitting at is opt-in.
6. **The test pair.** The server runs in the test VM (`nuck10`), the client on the Snapdragon
   laptop. Checked over SSH on 2026-12-11: `nuck10` is a physical GMKtec NucBox K10 (x64,
   Windows 11 Pro 10.0.26300) with Intel Iris Xe graphics, so the hardware encoder of task 4 is
   Intel's. Not yet known: whether a display is attached, which Desktop Duplication needs for
   the console session.
