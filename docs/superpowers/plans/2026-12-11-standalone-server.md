# Standalone Server Implementation Plan (plan 5)

> **Status: accepted (2026-12-11); tasks 1 to 7 implemented and merged into `master` on
> 2026-12-12 (pull request 9); some of task 7's hand checks are open (`docs/verification.md`).** The decisions at the
> end were made by the user on 2026-12-11.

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
`ironrdp-egfx` an encoder input that is a D3D11 texture. (Done differently for the second part,
2026-12-12: `ironrdp-egfx` is OS-neutral and names no Direct3D type, so the texture input lives in
`ironrdp-egfx-native`'s own `MediaFoundationH264Encoder::encode(&ID3D11Texture2D, FrameSettings)`;
`ironrdp-egfx` is unchanged. Fork commits `22bd8d7f`, `658bf387`, pushed and pinned 2026-12-12.)

Where things are: the fork's `media_foundation/encoder.rs` (transform choice, video processor,
asynchronous event loop, capabilities, refinement probe); `rmstsc-platform`'s neutral
`encode::GpuEncoder` (Windows: `windows/encode.rs`) and the capture's `GpuDevice` and
`latest_gpu()`; `rmstsc-server`'s `h264::GpuScreenEncoder` behind `ScreenEncoder` and the pure
`rate::RateControl`. `--no-gpu-encode` keeps OpenH264. `EncoderPreference::Auto` uses the GPU
encoder for the real capture only; memory sources (the test pattern, the e2e fakes) stay on
OpenH264 unless `HardwareOnly` is asked for, because the video processor's colour is about one
level off (below) and the existing end-to-end thresholds were set for OpenH264's exact
conversion.

- [x] Hardware encoder found on the capture's adapter, software encoder as the fallback.
  Low-latency mode, no B-frames, in-band parameter sets, a key frame on request, and quality set
  per frame. (`MFTEnum2` with `MFT_ENUM_ADAPTER_LUID`, the adapter-filtering form of
  `MFTEnumEx`; then Microsoft's software MFT; OpenH264 last. An endless GOP: key frames only at
  the start and on request, tested over 40 frames. The quantiser is set per frame with
  `CODECAPI_AVEncVideoEncodeQP` in quality mode, so the bit rate is not set per frame; rate
  control works through the quantiser, see below. Found on both GPUs: asynchronous, low latency,
  no B-frames, per-frame QP, High profile. A probe at start (a coarse key frame, then the same
  picture finer) shows whether an ordinary frame sharpens a still picture: yes on Qualcomm, Intel
  and the software MFT, so a change of quality step is no key frame there; OpenH264 keeps its key
  frame per change. End-to-end test `our_client_decodes_the_pattern_encoded_by_the_gpu`: one key
  frame in 17, motion and sharp pass as ordinary frames.)
- [x] The captured texture goes to the encoder on the GPU (colour conversion to NV12 with the
  video processor); nothing is read back to memory on this path. (The capture's device is now
  made with video support and its own copy of each frame is the encoder's input; the encoder is
  made again when capture is recreated or an encode fails. Tested with a texture on the device
  (`a_gpu_frame_is_encoded_where_it_is`, laptop and `nuck10`); the test on the real captured
  screen (`the_captured_screen_is_encoded_from_the_gpu`) was skipped on 2026-12-12 because the
  laptop's lock screen was in front, and cannot run over SSH. Colour: the video processor is told
  RGB full range to YCbCr BT.709 full range (`DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709`) and the
  media types say BT.709 full range. Measured on both GPUs: luma exact, chroma 0.7 to 1.3 levels
  low (0x204080 gives U 163, V 108 for 163.7 and 109.1), so an RGB channel up to about 2 off;
  the older colour-space flags give the same. The SPS's VUI says full range on all three
  encoders; Qualcomm also writes BT.709 primaries, transfer and matrix, Intel and the software
  MFT write no colour description (our client applies BT.709 full range regardless). Only the
  software MFT reads the NV12 picture back.)
- [ ] Gradual refresh instead of large key frames (intra refresh), where the encoder offers it
  (`CODECAPI_AVEncVideoIntraRefreshMode` or the vendor's equivalent): a key frame then goes out
  only at the start and on a request. Checked per encoder; without it, key frames stay on request
  only. Measured: the largest frame and the stall it causes, with and without. (Checked
  2026-12-12, not used: `CODECAPI_AVEncVideoGradualIntraRefresh` is reported by all three, but
  Qualcomm refuses every output type with it except value 2, with which every frame grows to
  key-frame size after about 25 frames; Intel takes 1 (no visible effect) and 2 (an intra
  stripe in every frame: 45 to 59 KB instead of 5 to 25 KB at 1920 x 1080, QP 30) and reads
  back 0 for anything else; the software MFT takes it and changes nothing. Key frames already go
  out only at the start and on request (endless GOP), so the largest frame is the first one:
  synthetic dense text 1.1 MB at 1920 x 1080 and 2.2 MB at 2560 x 1600 at QP 30 on both GPUs,
  with or without refresh; real desktops are far smaller (OpenH264's real-screen key frame was
  195 to 320 KB). A requested key frame is still a full IDR frame.)
- [x] Rate control from the client's acknowledgements and the measured bandwidth and round trip.
  (`rate::RateControl`, pure: the acknowledgement window being full, auto-detect's round trip
  over its baseline, the frames' acknowledgement round trip over its minimum and the bytes of the
  last second against auto-detect's bandwidth each count as congestion; the motion quantiser
  rises by 2 at most every 150 ms up to +12 (capped at 42) and comes down by 1 per calm second.
  The server now runs auto-detect. Unit tests only; not yet watched on a congested real link.
  Until 2026-12-12 (task 6) no round trip reached it: see task 6's note. Since then each session
  asks for a round-trip probe every 250 ms (`probe.rs`), and the bandwidth it compares with is
  only a measurement around one large write (the fork's `AutoDetectHandles::burst_bandwidth`): a
  measurement over a window of ordinary traffic counts our own frames, which made it raise the
  quantiser on an idle loopback (+12 over UDP, +2 over TCP) as soon as the probes ran.)
- [ ] AVC444 for exact colour in text: decided from measurements (decision 4). The Windows host
  sent AVC444 to our client in every measurement of plan 3. (Measured 2026-12-12, 1-pixel text
  on white at QP 16 through AVC420: black strokes 0.7 to 0.8 mean channel error, red, blue and
  green strokes 28 to 32 (up to 109 to 212): coloured thin text loses its colour. AVC444 sends a
  second 4:2:0 picture (the chroma view) per frame, so about twice the encode time: 2 x 9 ms at
  2560 x 1600 on Intel, 2 x 8 ms on Qualcomm, still within 60 frames per second, plus a shader to
  build the auxiliary view on the GPU. Not implemented in this task: the numbers say it is worth
  doing for coloured text; it is a task of its own.)
- [ ] Measured with the server on `nuck10`: encode time per frame, frames per second end to end with
  `rmstsc-gui` as the client, compared with the Windows host's numbers in `verification.md`.
  Encode time measured 2026-12-12 (release, synthetic dense text scrolling 24 rows a frame, from a
  texture on the GPU, conversion included; `gpu_encode_speed` and the fork's `encode_speed`):
  - Intel Iris Xe (`nuck10`, over SSH: Direct3D 11 and the hardware MFT work in session 0, screen
    capture does not): 2560 x 1600 median 9.1 ms (95th 11.9), about 24 KB a frame at QP 30, 87
    frames per second back to back; 1920 x 1080 6.7 ms (95th 8.5), 16 KB, 141 per second. Sharp
    pass as an ordinary frame at QP 16: 16.6 ms and 13.2 ms. Intel keeps refining an unchanged
    picture after the sharp pass (156 KB for the same picture again at 2560 x 1600; a 64 x 16
    change then 78 KB). Software MFT on its CPU: 24.8 ms and 14.1 ms.
  - Qualcomm Adreno X2-90 (the laptop): 2560 x 1600 median 8.0 ms (95th 9.6), 21 KB; 1920 x 1080
    4.2 ms, 14 KB; a 64 x 16 change 4 to 5 ms and 4 to 7 KB. Software MFT 6.6 ms and 4.5 ms.
  - Against OpenH264 on the laptop: 43 to 55 ms per ordinary frame at 2560 x 1600 (task 3), and
    99 ms on average on `nuck10` in a real session.
- [ ] Hand check with `rmstsc-gui` against `nuck10` (the server started in the desktop session):
  frames per second while scrolling and dragging a window, the encoder line in the server's log
  (Intel Quick Sync, GPU input), text sharp after motion stops, coloured text, the info panel's
  round trip; and `--no-gpu-encode` for comparison.
- [x] The GPU frame handle is an OS-specific type inside a neutral wrapper (a D3D11 texture on
  Windows; a DMA-BUF would be the Linux one), so the pipeline code above capture and encode never
  names Direct3D. The capture error type keeps OS-neutral cases; Windows-only causes are detail
  inside them. (Done 2026-12-12 ahead of the encoder: `capture::GpuFrame` from `Frame::gpu()`,
  its texture through the Windows-only `GpuFrame::d3d11_texture()`; see "Global constraints".)

## Task 5: Clipboard and sound

- [x] Clipboard glue: the machine's clipboard is shared with a session from the moment its
  clipboard channel is built (IronRDP does that only after authentication) until the channel is
  dropped; both ways, text and images; a takeover stops the first session's share and nothing it
  still says reaches the new client (validity flag on every message). (`clipboard.rs`:
  `ClipboardAccess`/`ClipboardShare`, `ClipboardFactory`, `SessionClipboard`; end-to-end with a
  fake clipboard on the server and a recording backend in our client:
  `text_and_images_are_copied_both_ways_while_a_client_is_connected`, the takeover test, and
  `--no-clipboard` sharing nothing. A mutation without the validity flag fails the takeover test.)
- [x] The real clipboard through IronRDP's `WinClipboard` on the server side, files included.
  (Implemented: `rmstsc_platform::ServerClipboard`, a thread of its own in a single-threaded
  apartment with a message loop, file transfer on, as in our client; IronRDP's `CliprdrServer`
  routes the file stream messages and drives the lock timeouts. Tested only that the thread starts
  and stops without touching the laptop's clipboard; the server role of `WinClipboard` and files
  are for the hand check.)
  2026-12-12, on `nuck10`: nothing was shared, and the laptop's clipboard blocked for 10 s after a
  copy on `nuck10`. The cause was in our client, and only our fast server showed it: the server
  sends Monitor Ready as the session starts, the client's clipboard answers at once, and that
  answer reached the supervisor before the engine's `Connected`, so it was discarded as input
  without a connection; the client's channel never became ready. Fixed in `rmstsc-session`:
  clipboard messages always go to the engine run, which passes them on only once its channel has
  asked (Monitor Ready; `ClipboardFactory::accepts_messages`), so a copy made while connecting or
  for the previous channel is still dropped. Tests:
  `the_clipboard_channel_comes_up_when_the_clients_answer_beats_connected` (e2e, fake server
  clipboard, fails every time without the fix), the supervisor's
  `clipboard_messages_reach_the_engine_run_before_it_reports_connected`, and the ignored
  `this_machines_clipboard_is_shared_both_ways`: the real `MachineClipboard` (now public, for it)
  against our client's channel, text and an image each way, on the machine's clipboard (its text
  is put back). The server now logs each share's start and end (info) and warns when the
  clipboard's thread gets no COM apartment. Verified on `nuck10`: text both ways, an image both
  ways (laptop to `nuck10` only with a diagnostic client that announces while its window is active,
  since a script cannot deactivate it); files not (see `docs/verification.md`: the client cannot
  receive files because its clipboard thread has no COM; the scripted paste on `nuck10` never asked
  for the contents).
  Later on 2026-12-12, files both ways. The client: `rmstsc_platform::clipboard` makes the window's
  thread a single-threaded apartment (`OleInitialize`, balanced on drop) before it creates
  `WinClipboard`, which puts the remote side's files on the clipboard only on such a thread; winit
  initialises OLE only when it creates the window, after the clipboard. Test
  `the_windows_clipboard_can_put_remote_files_on_a_thread_without_com` (failed before: the thread was
  only in the implicit multithreaded apartment). The server needed no change: the old scripted paste
  (`Shell.Application`'s `Paste` verb inside a PowerShell started by a scheduled task) fetches the
  file list and never the contents, on our server as on any; a paste inside `explorer.exe` (an
  Explorer window opened on the folder, its own `Paste` verb, as IronRDP's live tests do) reads them.
  Also fixed in the fork: two clipboards created at once could fail on the window class
  (`c682814d`), and `ironrdp_cliprdr` logged file names at warn level for every file in a copied
  folder and for files left out of a copy (`b75e996c`, `4af131df`). Verified on `nuck10`, both ways,
  with our server and with Windows' own host: a 14-byte file, a 5 to 6 MB file, a folder with two
  files, a non-ASCII name, SHA-256 equal; a copy on the laptop during the session with the window
  inactive; no names in either log (`docs/verification.md`).
- [x] Sound: WASAPI loopback capture of the default output device in `rmstsc-platform`, sent over
  the sound channel as 16-bit PCM (offered: 48 kHz stereo first, then 44.1 and 22.05 kHz stereo,
  44.1 and 22.05 kHz mono), on the `RDPSND` static channel. ADPCM, G.711 and GSM exist in IronRDP
  but cost a codec block of delay per wave; not offered. (`rmstsc_platform::sound`: shared mode,
  event driven, the engine's own buffer (`hnsBufferDuration` 0), the mix format; the default
  device is compared every 500 ms and a change reopens the capture; a removed or reconfigured
  device (`AUDCLNT_E_DEVICE_INVALIDATED`) and no device at all are retried every second.
  `rmstsc-server`'s pure `audio.rs` converts any rate, float or 16/24/32-bit integer, 1 to 8
  channels (mixed down by speaker position) to what the client took; `sound.rs` runs one capture
  thread per session. Silence is not sent: silent packets only during 200 ms after the last
  audible one; MS-RDPEA needs no stream of waves, the client plays silence when none comes. At
  most 6 waves wait for the connection; a wave that finds no room is dropped, not queued.)
- [x] No sound capture while no client is connected. (The capture starts in the sound handler's
  `start`, only for a client that asked for audio and agreed on a format, and stops in `stop` or
  when the session ends or is taken over; end-to-end tests count the fake's opens and open
  captures: none before a client, none for a client without audio, none with `--no-sound`.)
- Measured 2026-12-12 on the Snapdragon laptop (release, `loopback_delay_with_silence_playing`,
  digital silence played on the default device so the engine runs; nothing audible): loopback
  packets of 480 frames (10 ms at 48 kHz float stereo), age of the first frame when read: median
  10.1 ms, 95th percentile 10.3 ms, longest 165 ms (the first packets after the start). From
  reading a packet to handing its wave to the connection the pipeline adds well under a
  millisecond (end-to-end test with a fake whose packets are 10 ms old: average capture-to-
  connection delay 10.02 ms, longest 10.11 ms, debug and release alike, with 44.1 kHz float
  converted to 48 kHz 16-bit). So a sound reaches the connection about 10 to 11 ms after the
  engine mixed it, plus the client's own playback buffer.
- [ ] Hand check with `rmstsc-gui` against `nuck10`: copy text and an image both ways (and a file
  from the laptop into Explorer on `nuck10` and back); play a video on `nuck10` and judge the
  sound's delay by ear against the picture; unplug or switch the output device while it plays;
  `--no-clipboard` and `--no-sound`; the start-up lines say what is shared. (Scripted 2026-12-12,
  no keys or clicks: text, an image and files both ways pass; the rest is open.)

Clipboard and sound capture go behind the same kind of interface as capture and the encoder (see
"Global constraints"), implemented for Windows only in this plan: the core's `ClipboardAccess`
and `SoundAccess`, the platform's `ServerClipboard` and `LoopbackCapture` (a "not supported"
error elsewhere), fakes through `ServerConfig::injected_clipboard` and `injected_sound`. Like
input, the machine's own clipboard and sound are used only with the real screen and input on.

## Task 6: Transport and resilience

- [x] The UDP side channel on (`with_udp_transport`), with our client's concurrent setup from
  plan 3; a client without UDP stays on TCP. (On by default on the listening port, `--no-udp`
  turns it off; each connection binds its own socket to the address its client reached. Needs
  inbound UDP on that port (3390) in the firewall; without it the session runs on TCP. Tested on
  loopback through a UDP relay in the test, counting bytes: the graphics go over UDP (2 s: 61
  frames, 13.6 KB of H.264, 27.8 KB of UDP to the client); UDP dropped from the start: connected
  and 20 frames acknowledged in 0.9 s on TCP, still one session after the setup gave up;
  `--no-udp`: the client never sends a datagram. UDP lost mid-session (dropped both ways, TCP
  fine): the fork falls back to TCP only when the RDP-UDP transport closes, which its idle
  timeout does after 65 s (not tested); before that the frame watchdog below ends the session
  after 15.1 s and the client resumes with the cookie, on TCP, frames flowing 1.9 s later.
  After a cut, and after a takeover of a session the server had not noticed, the new session's
  graphics go over UDP again.)
- [x] Reconnect cookie on, so a dropped link resumes without the password; test with
  `rmstsc-chaos`, including a server that is restarted (the cookie must then fail and the client
  must ask for the password once, not retry). (Cut link: resumed with the cookie 1.06 s after
  the cut, no fresh logon; the held key let go, the old session's sound capture, clipboard share
  and display request gone before the new session's (never two at once), a key frame, sound and
  clipboard back; no logon delayed by the throttle. Restarted server (same certificate, new
  cookie secret): the cookie is refused; our client holds the password from its logon (NLA) and
  logs on with it once, without asking the user; with the password changed meanwhile it stops
  with a failed logon after one connection, not retried. A client that gives up on a silent link
  itself (`--silence-timeout`) starts a fresh run with its password, not the cookie, and takes
  over the session the server had not noticed. The cookie stays inside IronRDP and is never
  logged.)
- [x] Heartbeat and TCP keepalive on the server's sockets, so the server also notices a dead
  client within about 15 s and frees the session. (`liveness.rs`. Every accepted socket gets the
  client's settings: keepalive after 5 s idle, 5 probes 1 s apart, 15 s bound on unacknowledged
  data (`TCP_MAXRT` on Windows), checked on the socket in a test; the time to notice a really
  dead link cannot be shown on loopback (the proxy's kernel answers) and is for the hand check.
  A write that makes no progress for 15 s ends the connection (a client that stopped reading:
  15.9 s in the test, the buffers fill first); no frame acknowledged for 15 s while the window is
  full ends the session (a client that stopped acknowledging: 15.1 s). Ending goes through a kill
  switch on the connection's stream, so it works while IronRDP waits on a write. The session's
  capture, display request, sound and clipboard end with it. Not detected: a stuck client while
  the screen is still (no frame is missing), a client that reads but does nothing else (an idle
  user looks the same). The RDP heartbeat is sent (every 5 s of silence, to clients that ask): it
  serves the client, the server learns nothing from it. A capture thread stuck 2 s at a time (a
  hung encoder) delays neither input (keys arrive in 63 ms) nor the next session (resumed
  1.05 s after a cut).)
- [x] Resize: the client's window size is either followed by changing the display mode or refused
  (decision 5). (Refused: no Display Control is offered, the session has the display's size
  whatever the client asks, and the client scales; changing the display mode stays opt-in and is
  not built. A mode change made on the server machine is followed: reactivation at the new size,
  new capture, new surface and encoder, a key frame; the client showed the new mode 0.17 s
  (H.264) and 0.25 s (bitmaps) after the change, also for a rotation. Our client does not reset
  its pipeline on the reactivation (it advertised its capabilities once). A redraw request and a
  client that resets its pipeline each give a key frame, the reset on a new surface: tested on
  the capture thread with a pipeline driven by the test, since our client sends neither.)
- Found and fixed (2026-12-12): rate control never got auto-detect's round trip, because the
  server never sent `ServerEvent::AutoDetectRttRequest` (IronRDP sends RTT probes only on that
  event, and the same event paces its bandwidth window over ordinary traffic). Bandwidth was
  measured only around a graphics write of 10 KiB or more (at most once a second, without
  probes), which the test pattern never makes. Now each session's display updates send the event
  every 250 ms, from the session's start to its end, one at a time after a stall (`probe.rs`,
  `ProbeSchedule` tested with a fake clock); nothing while no client is connected. IronRDP sends
  the probes only to a client that set `RNS_UD_CS_SUPPORT_NETCHAR_AUTODETECT` and has the message
  channel (fork commit `a0b7fe23`; before it, any client with the message channel got them);
  mstsc and our client set both. The probes travel on the TCP connection's message channel, also
  while the graphics go over UDP, so the round trip is TCP's. Rate control reads only the
  bandwidth measured around one large write (fork commit `f280524b`): with the probes on, the
  window measurement counted our own frames (122 kbit/s over TCP) or nothing (0 kbit/s with the
  graphics on UDP), and rate control took that for the link's limit. Our client does not answer
  the bandwidth measurement on the UDP tunnel (it drops the tunnel's sub-headers), so over UDP no
  bandwidth reaches rate control. End-to-end on loopback (debug build): round trips of 0 to 2 ms,
  one 7 ms, at every frame after the first answer, over TCP and with the graphics on UDP
  (`rate_control_gets_round_trips_*`); 13 probes in about 3.5 s; none before the client or after
  it left.
- [ ] Hand check against `nuck10` with `rmstsc-gui`: UDP in use (the server's start-up line
  offers it, its log has no "continuing TCP-only" warning, and the info panel's traffic rows,
  which count TCP only, stay small while a video plays); pull the laptop's network for 10 s and for 75 s during
  a session (resumes without a password prompt; the server's log says when it ended the old
  session); kill the client process (the server's session ends at once); change the resolution
  and rotate the display on `nuck10` during a session (picture follows, sharp); `--no-udp`; and
  with the firewall's UDP 3390 rule missing, the session still works on TCP.

## Task 7: Verification and docs

- [x] `docs/reference.md`: running the server, its options, the firewall rule it needs, what it
  cannot show. (Section "Server", 2026-12-12.)
- [x] `docs/verification.md`: what was run where. (Section "Plan 5", with `nuck10` in the hardware
  inventory, 2026-12-12.)
- [x] `README.md`, `CLAUDE.md`, the roadmap.
- [ ] The open hand checks, all against `nuck10` with the server started in its desktop session:
  H.264 in our client's info panel, text sharp after motion, coloured text, frames per second
  while scrolling and dragging, the encoder line (Intel Quick Sync, GPU input), the round trip,
  `--no-gpu-encode` and `--no-h264` (tasks 3 and 4); mstsc with H.264 (task 3); the test
  `the_captured_screen_is_encoded_from_the_gpu` in a desktop session (task 4); the real clipboard,
  text and images both ways, a file both ways, sound delay by ear, switching or unplugging the
  output device, `--no-clipboard`, `--no-sound`, the start-up lines (task 5); UDP in use, the
  laptop's network pulled for 10 s and 75 s, the time the server takes to notice a really dead
  link, the client process killed, a resolution change and a
  rotation on `nuck10`, `--no-udp`, the firewall's UDP rule missing (task 6); the lock screen, a
  UAC prompt, more than one monitor (task 2); rate control on a congested real link (task 4).

## Open risks

- **Hardware encoders differ per vendor.** Two are tested: Qualcomm (the Snapdragon laptop) and Intel
  Quick Sync (`nuck10`); NVIDIA and AMD are not. Plan 3 found a
  decoder defect on it with one stream. The software encoder stays as the fallback.
- **Desktop Duplication stops at the secure desktop** (UAC prompt, lock screen, Ctrl+Alt+Del). The
  client then sees a frozen or black picture until it ends. Only plan 6 removes this.
- **One machine for both ends.** With client and server on the same laptop the GPU does both
  jobs and the network is loopback, so the numbers are not those of two machines. `nuck10` can be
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
6. **The test pair.** The server runs on the test machine (`nuck10`), the client on the Snapdragon
   laptop. Checked over SSH on 2026-12-11: `nuck10` is a physical GMKtec NucBox K10 (x64,
   Windows 11 Pro 10.0.26300) with Intel Iris Xe graphics, so the hardware encoder of task 4 is
   Intel's. Not yet known: whether a display is attached, which Desktop Duplication needs for
   the console session.
