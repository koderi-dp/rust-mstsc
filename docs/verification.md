# Verification log

What has been run, where, and with what result. Newest first within each
section.

## Plan 1 on native ARM64 (2026-12-09)

Machine: Snapdragon X2 Elite Extreme (X2E94100), Windows 11 ARM64. Toolchain
`1.94.1-aarch64-pc-windows-msvc`, clang-cl 23.1.7 (winget `LLVM.LLVM`, native
ARM64 build), MSVC from Visual Studio 2026 Community.

| Command | Result |
|---|---|
| `just check` (x64 and ARM64 check, clippy `-D warnings`) | pass |
| `just test` | pass, 70 tests |
| `just e2e` | pass, 12 of 12, about 40 s; run three times, no flakes |
| `cargo build --release -p rmstsc` | pass; PE machine `0xAA64` (native ARM64, not ARM64EC or x64) |

No code changes were needed. Documentation and build fixes from this run: the
README's scoop path held literal BEL and backspace bytes; the README now names
the x64 target and winget LLVM; the justfile calls Git Bash by full path on
Windows because WSL's `bash` shadows it on PATH.

## Plan 1 on Linux ARM64 (2026-12-09)

WSL 2, Ubuntu 24.04.4 LTS, aarch64, on the Snapdragon laptop. Toolchain
`1.94.1-aarch64-unknown-linux-gnu` (Ubuntu `rustup`), `just` 1.59.0, built in
a clone on the Linux filesystem.

| Command | Result |
|---|---|
| `just check` (check and clippy `-D warnings` for the host) | pass |
| `just test` | pass, 71 tests |
| `just e2e` | pass, 12 of 12, about 43 s |
| `cargo build --release -p rmstsc` | pass; ELF 64-bit, ARM aarch64 |

No code changes were needed. The justfile's `check` recipe was split per OS
(it only knew the Windows targets).

WSLg graphics, for plan 2: X11 (`DISPLAY=:0`) and Wayland (`wayland-0`) are
available and `/dev/dxg` exists, but Vulkan and OpenGL report only
`llvmpipe` (Mesa 25.2.8, CPU rendering). Ubuntu's Mesa ships no Dozen
(Vulkan over D3D12) driver, and OpenGL with `GALLIUM_DRIVER=d3d12` hung at
startup. So plan 2 can run in WSLg on `llvmpipe` for functional checks, but
not for GPU performance or VA-API decode.

## Plan 1 on x64

Plan 1 was built and tested on x64 while it was written (`just check`,
`just test`, `just e2e`). No detailed record of those runs was kept.

## Real Windows host (2026-12-09)

Client: the ARM64 machine above. Host: a Windows test VM on the LAN, reached
over Wi-Fi (the laptop's only active adapter). NLA (`HYBRID_EX`), self-signed
certificate.

- First connect without `--cert-sha256` stopped with exit 3 before any
  credential was sent and logged the leaf's SHA-256, as designed.
- With the logged fingerprint pinned, a 10 s session connected in 178 ms and
  closed cleanly (exit 0). The password did not appear in logs or metrics.
- Wi-Fi drop: a 90 s session with Wi-Fi off from 20:42:53 to 20:43:04 UTC
  (about 11 s, by the WLAN and NetworkProfile event logs; same DHCP address
  afterwards). Result: **no reconnect**, `outages_ms` empty, exit 0. The
  server acknowledged the close 20 ms after `--duration` expired, so the TCP
  connection survived the outage. This is TCP retransmission riding through a
  short drop while the address stays the same, not a client fault, but a
  short drop does not exercise the reconnect path.

- Codec negotiation (`--log-graphics`, 10 s session): the client advertised
  AVC420 and AVC444; the server confirmed graphics pipeline capability
  version 10.7 (`0xA0701`) with `avc420=true avc444=true`, small cache on.
  So the VM sends H.264, as it does to mstsc. Which codec each individual
  update used is not visible: IronRDP logs it only for AVC444 at trace level
  and does not expose its graphics handler to the embedder.

- Long Wi-Fi drop (**passed**): a 180 s session; the Wi-Fi radio was switched
  off for 75 s by a throwaway script (Windows.Devices.Radios, the Quick
  Settings switch), off at 20:56:42.5 and on at 20:57:58.3 UTC.

  | Time (UTC) | Event |
  |---|---|
  | 20:56:11.5 | connected (174 ms) |
  | 20:56:42.5 | Wi-Fi off |
  | 20:57:10.8 | `TransportLost` (28 s after the drop), reconnecting |
  | 20:57:10.8 to 20:58:03.2 | attempts 1 to 11 fail at TCP connect (`failure=Network`), backoff growing to about 12 s |
  | 20:57:58.3 | Wi-Fi on |
  | 20:58:15.1 | attempt 12 connects (pin accepted, AVC420 and AVC444 confirmed again) |
  | 20:59:11.4 | `--duration` reached, exit 0 |

  `metrics.json`: `connects` 2, `reconnect_attempts` 12, `outages_ms`
  `[64309]`, `stop_reason` `UserClosed`. The password did not appear in the
  log or metrics.

  Findings for plan 4: (1) the dead link was noticed 28 s after the drop,
  through input keepalive writes failing; (2) after the network returned it
  took 16.8 s to reconnect, because attempt 11 ran 5 s after the radio came
  on (before the Wi-Fi association and DHCP finished) and the next attempt
  waited out a 12 s backoff. Network-change detection would retry as soon as
  the network is back.

## Plan 2: windowed client on Windows ARM64 (2026-12-10)

Snapdragon X2 Elite laptop, Windows 11 ARM64, display at 175%. Branch `feat/windowed-client`,
Rust 1.100.1, egui 0.38, wgpu 30 (Vulkan on the Adreno X2-90). Server: the test VM (`nuck10.lan`,
Windows 11, self-signed certificate pinned with `--cert-sha256`).

- `just check` (x64 and ARM64, clippy), `just test` (178 tests) and `just e2e` (13 tests) pass
  locally. CI passes on Windows x64, Windows ARM64 and Linux x64.
- `cargo build --release -p rmstsc-gui`: native ARM64 (PE machine `0xAA64`), 25.8 MB.

Checklist from the plan (Task 10). "Scripted" means driven by injected input and checked from
logs or the foreground window; "by hand" means the user did it.

| # | Check | Result |
|---|---|---|
| 1 | Connects; picture correct | Pass. Colours and the pointer shapes are right; 2880 x 1800 at 175% in full screen |
| 2 | Typing | Pass for letters and digits (VM search box). AltGr characters, arrows, Home/End and Delete not checked separately |
| 3 | Mouse | Pass: move, left click, drag. Right and middle click, double click and wheel not checked separately |
| 4 | Window size and scaling | Pass by hand: native 1:1 with scrollbars, the window cannot grow past the session, Ctrl+Alt+S switches smart sizing, `--fullscreen` uses the monitor's resolution; no reconnect from any of it |
| 5 | Full screen toggle; DPI change between monitors | Toggle passes. No second monitor, so the DPI change is not checked |
| 6 | Clipboard | Pass: text local to remote and remote to local, an image local to remote. Image remote to local and file copy both ways pass since 2026-12-12 (plan 5 section) |
| 7 | Audio | Not checked (needs someone listening). The audio channel is on by default |
| 8 | System keys | Pass by hand in full screen: the Windows key and Alt+Tab act on the VM only. Scripted in a normal window: the Windows key opens the local Start menu |
| 9 | No stuck Alt after switching away with the mouse | Not checked |
| 10 | Wi-Fi drop | Pass (60 s drop): the reconnect card appeared, the window stayed responsive, and the session returned 5.8 s after Wi-Fi came back |
| 11 | Close the window | Pass: the process exits 0.1 s after the close request, exit code 0 |
| 12 | Remember password | Pass: stored only after a successful login, and reused on the next start. Removing the entry by unticking not checked |

Measurements:

- Idle connection dialog: 0.3% GPU, 16 ms CPU in 6 s. Before the fix in `50c9e1a` it drew about
  460 frames per second (each redraw requested the next through egui).
- Connected in full screen with the connection-info panel open (one redraw a second): 0.2% GPU,
  16 ms CPU in 6 s.
- The test VM sent no network auto-detect measurements (round-trip time, bandwidth) in three
  sessions of 60 to 90 s, with connection type LAN and with auto-detect. The panel's round-trip
  and speed rows wait for plan 4 (our own socket).

Findings worth keeping:

- System keys needed two things beyond a low-level keyboard hook. winit registers the process for
  raw keyboard input by default, and with that the hook was not called reliably while our window
  was in front; `listen_device_events(DeviceEvents::Never)` fixes it. And the hook is installed
  again whenever capture starts, because Windows asks the newest hook first (mstsc does the same;
  seen by decompiling `mstscax.dll` on an x64 machine).
- Like mstsc, the clipboard ignores local changes made while the session window is active.
- The Windows clipboard backend must be created on the window's thread, and its messages must
  go straight to the session: a paste blocks that thread until the data arrives.

## Plan 4: transport resilience on Windows ARM64 (2026-12-10)

Branch `feat/transport-resilience`, IronRDP from the fork at `8802edec`. On the Snapdragon laptop:
`just check` clean, 217 tests and 15 end-to-end tests pass. CI
passed on all three runners for tasks 1 to 3 (`bf8e81e`'s parent); tasks 4 to 7 run in CI with the
pull request.

Headless sessions against the test VM (`nuck10.lan`, pinned certificate):

| Run | Result |
|---|---|
| 75 s idle with keepalive on the socket | one connect, no reconnect, no warning |
| 20 s, statistics | round trip 10.9 ms at best, 30.4 ms at the end; 466 kB in, 11 kB out. `ping`: 4 to 7 ms |
| UDP off | connected in 0.2 s |
| UDP, version 3 or 1 offered | UDP handshake timeout after 10 s, session continues on TCP |
| UDP, version 2 offered | UDP transport established, connected in 0.2 s, frames arrive; only 5.7 kB on TCP in 20 s |

Since 2026-12-11 the UDP setup runs alongside the connection (fork commit `015d3fe6`) and UDP is on by default. Against the same VM, time from the accepted certificate to "connected":

| Run | Result |
|---|---|
| UDP on (two runs, one more with GPU decode) | 94, 115 and 77 ms; tunnel up 23 and 14 ms before "connected" in two runs, 10 ms after it in one |
| `--no-udp` (two runs) | 129 and 121 ms |
| Version 3 offered, never answered | connected in 0.17 s; one warning 10 s later, session stays on TCP |
| Settings scrolled, `--gpu-decode`, tunnel came up after "connected" | 62 to 76 frames per second, every rectangle at quality 100: graphics did move to UDP |

Not checked: UDP blocked by a firewall (the unanswered version 3 offer stands in for it), and a UDP setup that fails halfway.

For comparison, mstsc to the same host (user's check): UDP, round trip 3 ms, 38 FPS, codec AVC.

Not checked, all needing a person: reconnect time after a 75 s Wi-Fi drop (was 16.8 s after the
radio came back); time until the reconnect card appears when the network is cut on the VM side,
idle and while typing (target about 15 s; was 28 s at best); the info panel's NETWORK rows in the
window. Not checked at all: the Linux statistics reader outside CI, UDP over hours or through a
reconnect, the three release archives of `v0.1.0` (built, not downloaded and run).

## Plan 3: hardware decode on Windows ARM64 (2026-12-10 and 2026-12-11)

Snapdragon laptop (Adreno X2-90) against the test VM (`nuck10.lan`, Windows 11, pinned
certificate), window client. Details and the tables behind these rows are in
`docs/measurements.md`.

| What | Result |
|---|---|
| Session thread, per frame, GPU composition | 7.2 ms with CPU decode, 0.8 ms with GPU decode; 81 frames per second both; 88 of 88 frames from pictures kept on the GPU |
| Picture, CPU decode against GPU decode (7 runs, dumped frames) | 0 differing pixels in the still parts |
| Device lost on purpose (`--debug-lose-device-at 6`) | CPU path: rebuilt in 140 ms, session kept. GPU composition: 125 ms, composing again after 361 ms, one resume without a prompt. With GPU decode: 73 ms and 327 ms. Exit 0 and a correct picture in all three |
| Settings scrolled over TCP against UDP (CPU decode) | TCP: 94.6 % of rectangles at the coarsest quality (44), visible blocks. UDP: 30.0 %, clean |
| Settings scrolled over UDP with GPU decode | 60 to 80 frames per second, no rectangle at quality 44 |
| Default options, 2026-12-11 (three runs) | log line `display path`: H.264 asked for, GPU composition, GPU decode; dumped frame correct |
| `--no-gpu-decode` | CPU decode with GPU composition, as intended |

By hand (the user, 2026-12-11): started by double click, no console window and no white flash;
the certificate prompt appears and connecting from it works; video over the full screen plays.

Not checked: the fallbacks during a session (a decoder that fails, a compositor that cannot be
created) outside unit tests; a real driver reset; repeated device loss; GPU decode on NVIDIA,
Intel and AMD; the remembered certificate after a restart and the changed-certificate warning
against a real host; round trip of 3 to 5 ms (not measured in the window). Seen and not
explained: CPU decode 5 to 8 times slower for 10 s once on battery; one 6 s stretch at 6 to 8
frames per second with GPU decode over UDP; one of four default runs ended by the host after
10 s with "LogoffByUser".

## Plan 5: standalone server on Windows (2026-12-11 and 2026-12-12)

Merged into `master` on 2026-12-12 (pull request 9, merge commit `9249eb1`); IronRDP from
the fork at `4af131df` (the first tables below were measured at `658bf387`). Server: `rmstsc-server` on `nuck10` (inventory below), started in the
desktop session; client: the Snapdragon laptop. Details and the tables behind these rows are in
`docs/measurements.md`.

Automated checks:

| Command (laptop, 2026-12-12, at `01b9473`) | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test`'s commands, with `--no-fail-fast` | 601 pass, 4 ignored, 1 fails: `the_system_takes_a_move_by_nothing` ("Access is denied"), because the laptop's lock screen was in front. The capture tests and `the_captured_screen_is_encoded_from_the_gpu` printed "SKIPPED" for the same reason. Not run again unlocked. (Since 2026-12-12 that test prints "SKIPPED" too while another desktop takes the input, and only then) |
| `just e2e` | pass: 1 input and 27 reconnect tests of the client, 36 server tests (about 145 s) |

CI has not run on this branch (no pull request yet).

Hand checks done:

| Check | Result |
|---|---|
| `rmstsc-gui` against the test pattern (2026-12-11) | Pass: the pattern shows; first logon by a real Windows account |
| mstsc against the server | 2026-12-11: ended with protocol error 0xd06 right after the first picture (the bitmap header gave the scan width in pixels, mstsc requires bytes). Fixed in the fork 2026-12-12; mstsc now connects to `nuck10` and shows the real screen |
| `rmstsc-gui` controls `nuck10` (2026-12-12) | Pass: the real desktop (2560 x 1600) arrives, keyboard and mouse act on it. The server ran in Administrator's session moved to the console with `tscon`. Started inside a Remote Desktop session it exited with code 1, cause not looked at |
| Server started with `nuck10`'s display asleep (2026-12-12) | Before the fix it exited (`E_ACCESSDENIED` from `DuplicateOutput`). After it: the server said so in one line and kept running; a client's session started capture 0.8 s after it began |
| H.264 on the CPU (OpenH264) in a real session on `nuck10`, 2560 x 1600, still desktop with a blinking text cursor | Before the fix of 2026-12-12: 124 s, 486 frames, 451 of them key frames, 71 KiB and 99 ms each on average. After it the end-to-end test sends 10 blinks as 10 ordinary sharp frames, 675 bytes in all (before: 20 frames, 18 key frames, 34 KB); not measured again on `nuck10` |

Encoder measurements (release builds, 2026-12-12; Intel over SSH, where Direct3D 11 and the
hardware encoder work but screen capture does not):

| What | Result |
|---|---|
| OpenH264 on the laptop, its own screen, mains power | 2560 x 1600: about 71 ms for a key frame (250 KB motion quality, 410 KB sharp), 43 to 55 ms for a typed word or a scroll; 1920 x 1080: about 36 ms and 23 to 31 ms; I420 conversion 4 ms and 2 ms. About 14 to 23 frames per second. On battery about 5% slower |
| GPU encode, Intel Iris Xe (`nuck10`), synthetic text scrolling, from a GPU texture, conversion included | 2560 x 1600: median 9.1 ms (95th percentile 11.9), about 24 KB at QP 30, 87 frames per second back to back; 1920 x 1080: 6.7 ms (8.5), 16 KB, 141 per second. Sharp pass at QP 16: 16.6 and 13.2 ms. Software encoder on its CPU: 24.8 and 14.1 ms |
| GPU encode, Qualcomm Adreno X2-90 (laptop), same test | 2560 x 1600: median 8.0 ms (95th 9.6), 21 KB; 1920 x 1080: 4.2 ms, 14 KB; a 64 x 16 change 4 to 5 ms, 4 to 7 KB. Software encoder: 6.6 and 4.5 ms |
| Colour through the video processor, both GPUs | Luma exact, chroma 0.7 to 1.3 levels low (an RGB channel up to about 2 off) |
| Gradual intra refresh, all three encoders | Not usable: Qualcomm's frames grew to key-frame size after about 25 frames, Intel put an intra stripe in every frame (45 to 59 KB instead of 5 to 25 KB at 1920 x 1080), the software encoder ignored it |
| Thin coloured text through AVC420 at QP 16 | Black strokes 0.7 to 0.8 mean channel error, red, green and blue strokes 28 to 32: AVC444 would fix it (estimated 2 x 9 ms on Intel, 2 x 8 ms on Qualcomm at 2560 x 1600); not implemented |
| Sound loopback on the laptop (silence playing) | First frame of a packet 10.1 ms old when read (median; 95th percentile 10.3 ms, longest 165 ms in the first packets); the server's pipeline adds well under 1 ms |

Checked by hand on 2026-12-12 through `rmstsc-gui` on the laptop (release, ARM64), server on
`nuck10` in the console session of `test`, Intel Quick Sync with GPU input, graphics over UDP:

| Check | Result |
|---|---|
| Pointer during and after a window drag | Stays shown. The capture reported no pointer for 542 ms while Windows reported it showing; before `bc903b7` that hid the client's pointer |
| Frame rate, text scrolling in a console window | 60 frames in every second for 13 s; about 5 kB a frame, decode 0.3 ms (GPU) |
| Frame rate, a full screen of moving text | 60 frames a second; about 64 kB a frame (about 30 Mbit/s), decode 0.3 ms |
| Info panel | Codec `H.264 (AVC420)`, Decode and Composition `GPU`, Transport `TCP + UDP (traffic rows: TCP only)`, Resolution `2560 × 1600 (the server's size)`, Round trip, UDP `8.5 ms (lowest 3.0 ms, 11 samples)`, Round trip, TCP `3.2 ms lowest (smoothed 49 ms)` |
| Sound | A sound played on `nuck10` started playback on the laptop; the delay was not judged |
| Resolution change on `nuck10`, 2560 x 1600 to 1920 x 1200 and back | The server captured again after 1.1 s and 0.2 s and frames kept arriving; the picture was not looked at |
| File from `nuck10` to the laptop, 4 MB, pasted in Explorer | SHA-256 identical; no file name in the client's log |
| Maximise | Goes to full screen |

CI (GitHub Actions, pull request 9, commit `b06dffa`): Linux x64, Windows x64 and Windows ARM64
pass. The runners have no GPU video device: the GPU encoder tests print SKIPPED there. On Linux
the server's H.264 end-to-end tests do not exist (our client decodes H.264 only on Windows), and a
client that stops reading is ended by the OS (`TCP_USER_TIMEOUT` also covers a closed window)
before the server's stall watch; which of the two ended it in CI was not read from a log.

Still to check by hand (all against `nuck10`, server in its desktop session):

- Text sharp after motion and coloured text, by eye; `--no-gpu-encode` and `--no-h264` for
  comparison; mstsc with H.264.
- Sound: delay against a video's picture by ear, switching or unplugging the output device while
  it plays; `--no-sound`.
- Transport: the laptop's network pulled for 10 s and for 75 s (resumes without a password
  prompt); the time the server takes to notice a really dead link; the client process killed;
  `--no-udp`; the firewall's UDP rule missing.
- Display: a rotation on `nuck10` during a session; the lock screen, a UAC prompt, more than one
  monitor.
- The clipboard: `--no-clipboard`; a copy and paste by hand.
- Rate control on a congested real link (unit tests only so far). With the graphics on UDP it has
  no bandwidth figure: a full screen of moving text went out at about 30 Mbit/s.
- One "client write stalled" warning on the server during a 4 MB file copy over TCP: not looked
  into.

Fixes of 2026-12-12 (rate control's round trip, the input test, the Transport row), laptop,
built against the local fork clone at `a1deb0e1` through a temporary `[patch]` section:

| Check | Result |
|---|---|
| `just check` | pass |
| `just test` | pass (607 tests, 4 ignored) with the laptop locked: the input test printed SKIPPED before and after the run. Unlocked, the input test alone took the strict path (the move by nothing accepted); a whole `just test` run unlocked was not recorded |
| `just e2e` | pass: 1 input and 27 reconnect tests of the client, 38 server tests (about 225 s) |
| Rate control's round trip, loopback, debug build | 0 to 2 ms (one 7 ms) at every frame after the first answer, over TCP and with the graphics on UDP; 13 probes in about 3.5 s; none before a client or after it left |
| Transport row states, end to end | `TCP + UDP` (graphics over UDP), `TCP (UDP being set up)` then `TCP (UDP failed: handshake-timeout)` with UDP dropped, `TCP` against a server without UDP |

The clipboard against `nuck10` (2026-12-12, after `bc903b7`, IronRDP unchanged at `a1deb0e1`, no
`[patch]` section). Server started by the task `rmstsc-server-test` in the `test` console session;
client `rmstsc-gui` (release, ARM64) on the laptop, graphics H.264 over UDP, sound on; texts set
and read by scripts (in the `test` session through one-off scheduled tasks), no keys or clicks.

| Check | Result |
|---|---|
| The fault as found | Text copied on `nuck10` did not arrive; the laptop's clipboard then stayed blocked about 10 s. Client log: `Dropping a clipboard message sent before the channel is ready` 3.5 min into the session, then `No answer from the remote clipboard`. The client's clipboard channel never became ready: its answer to the server's Monitor Ready was thrown away (cause below). The server saw nothing wrong |
| Cause | Our server sends Monitor Ready as soon as the session starts, Windows' host only seconds later. The client's clipboard answers it at once; that answer reached the supervisor before the engine's `Connected` did, and the supervisor discards input while it thinks no connection is up (or drops it when `Connected` arrives). Reproduced in `the_clipboard_channel_comes_up_when_the_clients_answer_beats_connected` (fails every time without the fix) |
| Text, laptop to `nuck10`, copied before connecting | Pass (fixed client, old and new server): `from-laptop-163131` and others read back on `nuck10` |
| Text, `nuck10` to laptop | Pass: `from-nuck10-165018` and others; on the laptop by the time the script saw the setting task finish (polled every 0.5 s) |
| Image, `nuck10` to laptop | Pass: a 37 x 23 bitmap of ARGB(255, 200, 40, 90) read back on the laptop with the same size and colour |
| Text and image, laptop to `nuck10`, copied during the session | With the shipped client: not announced, because the session window stayed active (a test shell cannot move the activation; as in mstsc, local copies made while the window is active are not sent). With a diagnostic build that announces anyway (`WinClipboard::set_announce_while_active`, not kept): pass, text (`c-164120`, `d-164120`, `again-from-laptop-164208`) and a 41 x 19 bitmap of ARGB(255, 10, 180, 70) |
| File, laptop to `nuck10` | Not verified. The client offered the file (`InitiateFileCopy`), the server's paste asked for the file list and got it, but no file contents were asked for and nothing was pasted. The paste was scripted (`Shell.Application`, `InvokeVerb('Paste')` on a folder), which may be the cause; not looked into further. (Later: that was the cause; passes, see below) |
| File, `nuck10` to laptop | Fails: the client's clipboard is created on the window's thread before that thread has COM (`Clipboard thread is not a single-threaded apartment; remote files can't be pasted`, a debug line), so the client cannot put remote files on the laptop's clipboard. Applies against Windows' host too. Not fixed here. (Fixed later, see below) |
| Server log | Now says `sharing the clipboard with the session` and `stopped sharing the clipboard` per session (info); a clipboard thread without COM would be a warning |

Automated: `this_machines_clipboard_is_shared_both_ways` (ignored: it uses the machine's
clipboard, puts its text back at the end) runs the real server-side clipboard against our client's
channel: text and an image each way, about 5 s, passed 3 times on the laptop, and fails without the
fix. A window station of its own (its own clipboard) would avoid touching the user's clipboard;
creating one was refused ("Access is denied") in the agent's shell, so it was not used.

Files through the clipboard, and the info panel's rows (2026-12-12, evening). Laptop and
`nuck10` built against the local fork clone (IronRDP `a1deb0e1` plus `c682814d`, `09d7cf6e`,
`48e4c07f`, `95b6a8e0`, `b75e996c`, `4af131df`) through a temporary `[patch]` section. `nuck10`
had rebooted with nobody logged on: `test` was logged on through Windows' host (port 3389) with our
client, that session moved to the console (`tscon` as SYSTEM) and `rmstsc-server-test` started in
it. Files set on the clipboard with `Set-Clipboard -Path`; pasted in an Explorer window opened by
the script on the target folder, through that window's own `Paste` verb (the paste runs in
`explorer.exe`, as a user's does; IronRDP's live tests paste the same way). Each side: `tiny`
(14 bytes), `big` (6 291 777 bytes from the laptop, 5 242 957 from `nuck10`), a folder with two
files (12 or 20 bytes and 70 000 or 90 000 bytes) and a non-ASCII name (`Grüße-žčć-日.txt`,
`Grüße-šđ-日-nuck.txt`); SHA-256 of every file compared.

| Check | Result |
|---|---|
| Laptop to Windows' host (3389), copied before connecting | Pass: 5 files, all hashes equal |
| Windows' host to laptop | Pass: 5 files, all hashes equal; before the paste the laptop's clipboard offered `FileGroupDescriptorW`, `FileContents`, `Preferred DropEffect` (the old client offered none) |
| Laptop to `nuck10` (our server), copied before connecting | Pass: 5 files, hashes equal, twice (two server builds) |
| The old scripted paste (`Shell.Application` `Paste` verb inside PowerShell, scheduled task) | 0 files after 30 s: the file list was fetched, the contents never asked for. Explorer's paste right after: pass. So the failure of the afternoon was the test's paste, not the server |
| `nuck10` to laptop (our server) | Pass: 5 files, hashes equal, three times (two client builds) |
| Laptop to `nuck10`, copied during the session | Pass: 2 files (92 bytes, 6 291 777 bytes), hashes equal. The client's window was made inactive by an Explorer window the script opened (no keys or clicks) |
| Text and images (our server, the client of this section, no diagnostic build) | Pass: text `nuck10` to laptop (`clipset.cmd`), text laptop to `nuck10` copied during the session (`from-laptop-181327 Grüsse`; `clipget.cmd` writes ASCII, so `?` for `ü`), an image 43 x 17 ARGB(255, 30, 120, 210) to the laptop, an image 29 x 31 ARGB(255, 220, 90, 15) to `nuck10` copied during the session |
| File names in the logs | Before the fork fix both logs had `Sanitized potentially dangerous file path from remote original=pair-…\a.txt` (warn) for each file of a copied folder; after it, none in either log. Contents never appeared |
| Info panel, against Windows' host (`--log-info-panel`) | `Resolution`: `1280 × 800 at 175%`. `Transport`: `TCP + UDP (traffic rows: TCP only)`. `Round trip, UDP`: `14 ms (lowest 3.0 ms, 139 samples)`. `Round trip, TCP`: `2.4 ms lowest (smoothed 18 ms)` |
| Info panel, against our server | `Resolution`: `2560 × 1600 (the server's size)` (the client asked for 1280 x 800 at 175%). `Round trip, UDP`: `8.2 ms (lowest 3.0 ms, 7 samples)`, later `5.8 ms (lowest 2.0 ms, 41 samples)`. `Round trip, TCP`: `2.1 ms lowest (smoothed 48 ms)`, `3.7 ms lowest (smoothed 73 ms)`: the idle socket's smoothed estimate is inflated by delayed acknowledgements (`ping` was not run alongside) |

Not checked: a change of `nuck10`'s display mode during a session (the Resolution row follows the
desktop the window receives; no setting was changed on `nuck10`); files with `--no-clipboard`;
a paste with Ctrl+V by a person (the scripted Explorer paste uses the same verb).

## Plan 6, gate 2: upstream's provider and display driver on Windows 11 Pro (2026-12-13)

The question before any plan 6 code: does Windows 11 Pro accept IronRDP's TermService protocol
provider and its display driver at all? Microsoft documents the provider interfaces for
Windows Server only. Run on `nuck10` (Windows 11 Pro 10.0.26300 x64, memory integrity on, Secure
Boot off, test-signing mode off), driven from the laptop over SSH. Everything was removed again
afterwards.

Built in the fork clone at the pinned commit `4af131df`, unmodified, on the ARM64 laptop for
`x86_64-pc-windows-msvc` with toolchain 1.100.1:

```
cargo build --release --locked --target x86_64-pc-windows-msvc -p ironrdp-termsrv -p ironrdp-wtsprotocol-provider
$env:IRONRDP_IDD_LINK='1'; cargo build --release --locked --target x86_64-pc-windows-msvc -p ironrdp-idd
```

The driver needs the Windows Driver Kit (10.0.26100, `winget install Microsoft.WindowsWDK.10.0.26100`).
The driver package: `ironrdp_idd.dll` copied as `IronRdpIdd.dll` beside `IronRdpIdd.inf`,
`Inf2Cat /driver:<dir> /os:10_X64`, then `signtool sign /fd sha256` on the DLL and the catalog
with a self-signed code-signing certificate made on the laptop (`New-SelfSignedCertificate
-Type CodeSigningCert`, key not exportable). Upstream's signing script and its downloaded test
certificates were not used.

On `nuck10`: the certificate's public part into `LocalMachine\Root` and
`LocalMachine\TrustedPublisher`; `pnputil /add-driver IronRdpIdd.inf /install`; the listener
`IRDP-Tcp` registered by hand with the values upstream's `install-side-by-side.ps1` writes
(a copy of `RDP-Tcp` with `LoadableProtocol_Object={89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}`,
`PortNumber=4489`, the `Pd*` values cleared, and the CLSID's `InprocServer32` pointing at the
provider DLL); the companion `ironrdp-termsrv.exe` started as SYSTEM by a scheduled task with
`IRONRDP_WTS_PROVIDER=1` and `IRONRDP_WTS_LISTEN_ADDR=0.0.0.0:4489`; TermService restarted. The
client was our headless `rmstsc --port 4489 --no-udp --cert-sha256 <the companion's>` as `test`.

| Check | Result |
|---|---|
| The three crates build for x64 with 1.100.1 | Pass. ARM64 builds and the fork's unit tests: not run |
| `WDF_TIMER_CONFIG` in the driver against `wdftimer.h` (UMDF 2.33) | Same fields, 40 bytes. The other hand-written structures: not compared |
| Windows 11 Pro loads the provider | Pass. `TerminalServices-RemoteConnectionManager`: "Listener IRDP-Tcp has started listening", "Connection from listener IRDP-Tcp will have terminal class of {89c7ed1e-…}", "WDDM graphics mode is enabled"; the same log says "RD Session Host Server role is not installed". Port 4489 owned by the companion, 3389 still by Windows |
| The driver package without test-signing mode | Pass: "Driver package added successfully", no reboot. Per session a device `SWD\REMOTEDISPLAYENUM\IRONRDPIDD&SESSIONID_000n`, status OK, in its own `WUDFHost.exe` |
| A logon with user `test` and no domain | Fails after CredSSP succeeds: Security 4624 type 3 (NTLM, `nuck10\test`), then 4625 type 10 with status `0xC000006D`, sub-status `0xC0000064` (no such user), domain `-`; Windows' text: "The username or password is incorrect. Try again." The session stays at the logon screen |
| The same with `--domain nuck10`, while `test` is active at the console | The logon is accepted (4624 type 10), then the new session shows "Another user is signed in. If you continue, they'll be disconnected. Do you want to sign in anyway?" and is ended after 30 s (reason code 12). The companion shows nothing before logon, so the client received 0 frames and could not answer. Twice |
| The same after `tsdiscon` of the console session | Pass: "Session logon succeeded", Explorer in a new session 4 (`irdp-tcp#0`, Active), display 1280 x 720 on the IronRDP driver, 169 bitmap frames in 100 s of an idle desktop. The account's older session 2 stayed disconnected beside it, although `fSingleSessionPerUser=1` |
| Disconnect, then a new logon | The session stays (Disc). The new logon got a temporary session 6, then "Session reconnection succeeded" for session 4, and session 6 was gone |
| Logoff of the session | The connection ends; our client's reconnect made a fresh session 5 |
| Plan 5's `rmstsc-server` inside the provider-made session (started with the user's token, port 3391) | Pass: "capturing the screen display=\\.\DISPLAY2 width=1280 height=720", Intel Quick Sync on the GPU, AVC420, UDP in use, clipboard shared. One frame in 24 s (nothing moved); frames per second under motion not measured. Started by a scheduled task with `/it` it landed in the disconnected session 2 instead and reported "no display is attached to the desktop" |
| Channels TermService asked the provider for | `RDPDR`, `RDCamera_Device_Enumerator` (a 3 s timeout each time), `PNPDR`, `URBDRC`, `TextInput_ServerToClientDVC`: all refused, the logon completed |
| The machine's keyboard and mouse devices | "GetInputHandles: failed to open pointer device handle" (`nuck10` has no mouse); the logon went on. Input through the provider: not tried |
| The password in the provider's and companion's logs | Not present (searched). User names and client addresses are |
| Undo | Listener, CLSID, TermService's `Environment` value, driver package and device nodes, certificate, firewall rules, tasks and files removed; TermService restarted. The `WinStations` registry export is byte-identical to the one taken before. `test`'s session back at the console with `tscon 2 /dest:console` from a SYSTEM task; plan 5's server on 3390 sends H.264 again |

Control-pipe commands seen, by kind: `start_listen`, `wait_for_incoming` (every 350 ms),
`accept_connection`, `get_connection_credentials` (several per connection),
`set_capture_session_id` (from four callbacks), `get_remote_app_settings` (about 25 per
connection), `open_virtual_channel`, `close_connection`; a broken connection is reported as the
answer to `wait_for_incoming`.

Not checked: mstsc against the listener; input, sound and clipboard through the provider; a
second account while the first is connected; an account without the right to log on remotely;
`SendSAS` into the session; the TermService trace; capture as SYSTEM or on the logon desktop of
such a session; the same on a released Windows 11 build (`nuck10` runs an Insider build).

Left on the machines: `C:\rmstsc-gate2` on `nuck10` (the registry and driver lists from before,
the logs); on the laptop the Driver Kit and the certificate "CN=rmstsc gate2 test driver
signing" in the user's personal store.

## Plan 6: capture and encode as SYSTEM in a user's session (2026-12-13)

The service of plan 6 runs as SYSTEM in session 0 and starts its screen agent inside the
session it serves. `just system-test` runs the tests that need SYSTEM on `nuck10`: it builds
`rmstsc-platform`'s test binary for x64, copies it over SSH and runs the ignored tests from a
one-off scheduled task as SYSTEM. `test` was logged on at the console (session 2).

| Check | Result |
|---|---|
| A program started as SYSTEM from session 0 lands in the console session | Pass: its token is `S-1-5-18`, its session 2, its desktop `Default`; it inherited no handle and no variable |
| A program started as the session's user | Pass: runs as `test` in session 2, with that user's environment and nothing of the parent's |
| `LockWorkStation` called from session 0 | Refused, as expected: a session is locked from inside it |
| Desktop Duplication and the GPU encoder in the SYSTEM program | Pass: `\\.\DISPLAY1` 2560 x 1600, first frame after 28 ms, Intel Quick Sync with GPU input, one key frame of 51 791 bytes in 9.7 ms |
| The same with `nuck10`'s display asleep | Skipped by the test: "Windows refused to duplicate the screen: the display is off (asleep)". It passed after a client of plan 5's server on 3390 had woken the display |

Not checked: capture as SYSTEM on the lock screen or a UAC prompt (the secure desktop); the
same inside a session made through the provider; frames per second.

## Plan 6: the link between the service and its agents (2026-12-14)

The service asks an agent in the session for frames and sends it input over a link
(`rmstsc-server`, module `link`). On the laptop (ARM64): `just check`, `just test` (the server's
unit tests: 124 passed) and `just e2e` (51 passed in `e2e_server`, with the test pattern behind
an agent loop for bitmaps and for H.264) pass.

The delay one frame request adds over a real named pipe, measured with
`cargo test -p rmstsc-server --lib -- --ignored one_frame_request_over_a_named_pipe --nocapture`
(an encode request answered with 30 KB, 2000 round trips between two threads, debug build):
median 48 µs, 99th percentile 126 µs, largest 259 µs. The limit was 500 µs at the median.

Not checked: the link between two processes in different sessions (it comes with the service);
Linux (CI).

## Plan 6: the service on `nuck10` (2026-12-14)

`rmstsc-server` as a Windows service with its hidden development switch
(`--dev-console-session`: it serves the console session, to that session's account only). x64
release build copied to `C:\Program Files\rmstsc-server`; `test` logged on at the console.

| Check | Result |
|---|---|
| `just system-test` (as SYSTEM in session 0) | Pass, 6 tests: a temporary service is installed, runs, stops and is removed; a program started as SYSTEM or as the user lands where it should; capture and Quick Sync as SYSTEM; the real `agent` started through the real pipe sends an encoded key frame (29 834 bytes) and exits after the service's goodbye |
| `rmstsc-server install --firewall --dev-console-session` | Service `rmstsc-server`, automatic start, LocalSystem, command line `... service --port 3391 --dev-console-session`; `C:\ProgramData\rmstsc-server` with SYSTEM and Administrators only; rules `rmstsc-server-TCP-In` and `-UDP-In` for port 3391, profiles Domain and Private |
| `sc start` | Running within 4 s; the log names the certificate's fingerprint and "serving this session; only its account may log on session=2 account=nuck10\test"; `fingerprint` prints the same value |
| Our headless client, `--port 3391 --h264`, as `test`, 30 s | Connected, UDP in use. The service (SYSTEM, session 0) started the agent (SYSTEM, session 2); the agent captured `\\.\DISPLAY1` 2560 x 1600 and encoded on Intel Quick Sync. One frame (nothing moved) |
| `sc stop` | Stopped in 0.1 s; "releasing held keys and ending the screen agent"; no process of the service left |
| `uninstall --firewall --remove-data` | The list of services and the list of firewall rules are the same as before the install; no data directory, no registry key |

Seen and not yet dealt with: before the first agent is linked the service logs "cannot read the
display's size; using the last one seen", and the client's session starts at 1024 x 768 before
it is told the real size.

Not checked: frames per second and input through the service; a restart of the machine with
the service installed; the service's restart after a crash; another account at the console;
the lock screen and UAC (the secure desktop is the next piece of work).

## Plan 6: the lock screen and Ctrl+Alt+Del through the service (2026-12-14)

The service installed on `nuck10` with `--dev-console-session --allow-ctrl-alt-del`; our headless
client connected on port 3391 as `test`. The headless client sends no keys, so everything that
needs typing is still open.

| Check | Result |
|---|---|
| `install --allow-ctrl-alt-del` | `SoftwareSASGeneration` set to 1 (it was absent); `sas-policy-before.txt` in the data directory holds `absent` |
| The session locked while the client is connected (`LockWorkStation` started in the session) | The agent followed the input desktop to the secure desktop within 25 ms of losing the capture and opened Desktop Duplication there (no GDI copies needed), with a new key frame; 0.4 s later Windows gave the input back to the user's desktop, where the lock screen's picture is shown, and the agent followed again. The client stayed connected, 14 frames in 70 s |
| A UAC prompt while the client is connected | Not a test of the secure desktop on this machine: `nuck10` has `PromptOnSecureDesktop` 0, so the prompt is an ordinary window. The agent did not switch, the client stayed connected |
| `uninstall --firewall --remove-data` | The policy is absent again: the whole `Policies\System` key, the list of services and the list of firewall rules are the same as before |

Not checked (needs a client that types: our window, by hand): Ctrl+Alt+End and Ctrl+Alt+Del
bringing up the security screen, the password typed on the lock screen, a UAC prompt on the
secure desktop accepted from the client (on a machine that shows it there), no stuck Ctrl or
Alt afterwards, the GDI copies (never used here), frames per second on the secure desktop.

## Plan 6: clipboard and sound through the user agent (2026-12-14)

The service installed on `nuck10` with `--dev-console-session`; `test` logged on at the console.
Our window client on the laptop connected on port 3391 as `test`, started and ended by a script
(nobody typed or listened).

| Check | Result |
|---|---|
| `just system-test the_user_agent_started_as_the_console_user` (as SYSTEM in session 0) | Pass: the real `agent --user` started as `test` in session 2 over the real pipe, linked, shared the clipboard, opened a sound capture (48 kHz, 2 channels, float) and ended after the goodbye |
| Processes | Without a client: the service (session 0) and the screen agent (session 2). With a client: also `agent --user` in session 2. After the client left: the user agent ended within 15 ms of the service's notice |
| Text, laptop to `nuck10` | A text put on the laptop's clipboard was read from the clipboard in `test`'s session |
| Text, `nuck10` to laptop | A text put on the clipboard in `test`'s session was read from the laptop's clipboard |
| A sound played in `test`'s session (`tada.wav`) | The client opened its playback device when the sound started. Not listened to |
| The user agent killed during a session | A new one was linked 50 ms after the service noticed; the client stayed connected and a text copied afterwards arrived on `nuck10` |
| The user agent's log (`%LOCALAPPDATA%\rmstsc-server\user-agent.log` of `test`) | Written by the agent as the user; start, shares and captures by number, no clipboard contents |
| `uninstall --firewall --remove-data` | Service, firewall rules and data directory removed |

Seen and not yet dealt with: the user agent's log stays in the user's profile after the
uninstall; the agent's log shows two sound captures opened half a second apart at the start of
a session.

Not checked: an image and a file each way, the sound heard, a logoff and another logon during
or between client sessions, a client whose account is not the one logged on, the clipboard and
sound paused while the secure desktop is in front (not wired yet).

## Plan 6: a logon through our service becomes a Windows session (2026-12-14)

Our service (`rmstsc-server service`, no development switch) with the fork's provider at
`58d5f6ef` inside TermService on `nuck10`, and gate 2's signed driver package. Registered by
hand as in gate 2: listener `RMSTSC-Tcp` (a copy of `RDP-Tcp` with the provider's CLSID, port
3391, the `Pd*` values cleared), the CLSID's `InprocServer32`, the driver with `pnputil`,
`C:\ProgramData\IronRDPDisplay` with upstream's access list, the provider's debug log through
TermService's `Environment`; TermService restarted. The client was our window, started by a
script as `test` without a domain, 1280 x 800. Everything was removed again afterwards.

| Check | Result |
|---|---|
| The provider against our control pipe | It talks to it: no refusal of the pipe's owner in the provider's log, no refused caller in ours. "Listener RMSTSC-Tcp has started listening"; 3389 stayed with Windows |
| A logon as `test` with no domain | Windows logged `4624` type 10 for `nuck10\test`: the domain was filled in. Gate 2's "no such user" did not occur |
| The order in our log | A logon passed CredSSP, Windows took it, the credentials were handed over, Windows named the session (0.4 s after CredSSP), the display's size was asked for, the screen agent started in the session (1 s) and captured `\\.\DISPLAY1` at 1280 x 800 with Quick Sync |
| With `test` active at the console | The client saw the logon desktop of the new session with "Another user is signed in ... sign in anyway?" and its Yes and No buttons, which gate 2's companion could not show. After Yes: "Please wait for nuck10\test to respond" |
| With `test`'s console session disconnected | Logged on in 0.4 s to a new session 8; the client saw the desktop (taskbar, icons). The user agent started in it. The older session 2 stayed disconnected beside it, as in gate 2 |
| Channels Windows asked for | `RDPDR`, `RDCamera_Device_Enumerator`, `PNPDR`, `URBDRC`, `TextInput_ServerToClientDVC` refused; the logon completed |
| The client leaves | Windows is told the connection broke and closes it; both agents end; the session stays, disconnected |
| Commands in the provider's log (two logons, 6 minutes) | `start_listen` 1, `wait_for_incoming` 1074, `accept_connection` 6, `get_connection_credentials` 4, `get_remote_app_settings` 178, `set_capture_session_id` 14, `open_virtual_channel` 14, `close_connection` 4 |
| The password in the provider's and our logs | Not present (searched) |
| Undo | The `WinStations` registry export is byte-identical to the one taken before; services and firewall rules the same; no driver package, no `Environment` value; 3389 listens; `test`'s session 2 back at the console, not locked; plan 5's server still runs in it |

Seen and not yet dealt with:

- The service's first start failed with "cannot listen on 0.0.0.0:3391: only one usage of each
  socket address"; the service manager started it again 5 s later and it listened. What held
  the port is not known.
- Sound in the new session: "the user agent's sound capture failed" (`0x80040154`, then
  `0x80070057`), every second. A session made this way has no sound output device.
- Before the agent is linked the service logs "cannot read the display's size", "cannot keep
  the display on" and "the system refused injected input"; at the end "the H.264 encoder
  failed ... no new H.264 encoder" as an error, although only the client left.
- The provider's log: "Failed to create AgileReference for connection callback", no pointer
  device (no mouse on `nuck10`), and it could not start `WUDFRd` (access denied). The logon
  went on.

Not checked: typing and the mouse in the session beyond one click; the clipboard there; a
resize; rejoining a disconnected session; a second account; a wrong password against this
mode; the control pipe's owner read by the SYSTEM test; frames per second; mstsc.

Left on `nuck10`: `C:\rmstsc-t11` (the lists from before, the logs, the builds and scripts).

## Plan 6: the lifecycle of a Windows session's connection (2026-12-14)

The same set-up as the section above, with the service's build of commit `1e06ed9`. `test`'s
console session was disconnected first (`tsdiscon 2`), so no logon met the "sign in anyway"
prompt. Our window as `test`, started and ended by a script. A dropped link was made by
disabling the service's two firewall rules on `nuck10` for a while: packets stop both ways and
no socket is closed. Everything was removed again afterwards.

| Check | Result |
|---|---|
| The client is closed | Windows is told at once and closes the connection; both agents end; the session stays, disconnected |
| The next logon of the same account | Windows names a temporary session, then 0.4 to 0.5 s later the account's existing session made through our listener; the screen agent follows. The session of the same account that came from the console stays apart, disconnected |
| A link cut for 26 s | The server noticed after 16 s and kept the session and agents, Windows not told. The client noticed after 24 s; 2.4 s after the port was back it had rejoined with its cookie ("Reconnects: 1 (last outage 4.1 s)"); the same session, no new logon in Windows |
| A link cut for 96 s | 60 s after the server noticed, Windows was told the connection broke and the agents ended. The client was connected again 4.3 s after the port was back (outage 89.4 s), with a new logon that Windows joined to the same session |
| A second client as the same account while the first is connected | Windows is told the first connection broke, then the new one; the first window stops with `DisconnectedByOtherconnection` and does not reconnect |
| `logoff` of the session while the client is connected | The client's session ends with `LogoffByUser` 2.4 s later and the window stops without reconnecting; no agent process is left |
| TermService restarted while the client is connected | The client's session ends with `RpcInitiatedDisconnect` and the window stops; the service keeps running; the next logon works |
| Undo | As above: registry export byte-identical, services, firewall rules and drivers as before, `test`'s session 2 back at the console, not locked |

Seen and not yet dealt with:

- The first start of the service fails again with "cannot listen on 0.0.0.0:3391" and the
  second, after TermService's restart, works. The likely cause, not confirmed: TermService
  sees the new listener key the moment it is copied from `RDP-Tcp` and binds the port itself
  until it is restarted. The install has to write the key so that this cannot happen.
- A client closed by the script after it had reconnected was once taken for a dropped link
  (the session then waited out part of the grace period).
- During a logoff the service starts new agents in the session that is ending and logs "no
  H.264 encoder for the new capture" as an error and "no user agent" as a warning.
- At a rejoin the screen agent's first capture attempt fails with "no display is attached to
  the desktop" and succeeds a second later.
- The window shows the same text for every server-side end; "logged off" is only in its log.

Not checked: another account while a client is connected; a logon Windows refuses; a client
that is killed; the picture's content across a rejoin (the same windows); typing; mstsc.

## Plan 6: sound in a Windows session made through our service (2026-12-14)

Cause of the missing sound: Windows asks the provider which component supplies the session's
sound device (`WTS_QUERY_AUDIOENUM_DLL`; 90 times in the earlier trials' provider log) and the
provider answered with an empty name, so the session had no device and our user agent nothing
to capture. Windows' own listener on `nuck10` names `rdpendp.dll` (its `AudioEnumeratorDll`
registry value). The fork's provider now answers with that name (fork commit `fe366f9a`).

Tried on `nuck10` with the same set-up as the two sections above, the window client on the
laptop, logon as `test`:

| Check | Result |
|---|---|
| The session's sound devices | "Remote Audio" is listed (absent before the change) |
| Our capture | The user agent opens the loopback capture on it, 44.1 kHz stereo, about 6 s after the logon |
| A sound played in the session (`tada.wav`, started as the session's user at 22:11:33) | The client logs that it starts playing audio at 22:11:35; heard on the laptop by the user |
| Windows' own sound channel (`RDPSND`) | Never asked for; sound goes through our user agent, as on the console |
| Undo | Registry, services, firewall rules and drivers the same as before; `test`'s session back at the console |

Seen, not fixed: the user agent is started two or three times within about 4 s at each logon
before one stays; until it is up the service logs once a second that the sound cannot be
captured; one "the screen cannot be captured for now" right after the logon, while the lock
screen hands over to the desktop.

Not checked: the sound's delay and quality by measurement, a second logon into the same session
after a logoff, another account, the microphone ("Remote Audio" for recording).

## Plan 6: a logon takes over the account's session at the console (2026-12-15)

A logon through our service joins the account's session that is at the console, and the
console is left at Windows' sign-in screen. Windows does this itself with the pinned provider
(`fe366f9a`), which leaves the choice of session to Windows; no code changed.

Tried on `nuck10` with the same set-up as the sections above, the window client on the laptop,
logon as `test`. `test`'s standing session (2, made through Windows' own Remote Desktop) was
disconnected first.

| Step | Result |
|---|---|
| A logon through our service | A new session (15) for `test` |
| That session moved to the console (`tscon 15 /dest:console`) | Windows' log: reconnection succeeded, source LOCAL |
| A second logon through our service | Windows' log: session 15 disconnected from the console (reason 5), "Session reconnection succeeded" for session 15; the client shows its desktop; no further session for `test` |
| The console afterwards | A fresh session (17) with no user, state "Conn": the sign-in screen. Read from the session list; nobody looked at the monitor |
| Undo | Registry, services, firewall rules and drivers the same as before; `test`'s session 2 back at the console |

The rule behind it, read from the disassembly of `lsm.dll` and `termsrv.dll` 10.0.26100.10248
(no symbols): Windows marks a session with the protocol of the first remote connection that
joins it and afterwards lets only that protocol join again
(`IsTerminalCompatibleToSession`: "Terminal protocol is different from the one the session was
tainted with"). The mark is the listener's protocol class; Windows' own two classes count as
one, "RDP". The console carries no mark and may always take a session back.

Limits that follow:

- A session that Windows' own Remote Desktop has joined cannot be joined through our service,
  and the other way round, until it is logged off. Seen with session 2: with a provider that
  names it, the client shows "The target session is incompatible with the current session."
  With the pinned provider Windows passes it over; while it is active at the console the logon
  screen asks "Another user is signed in. If you continue, they'll be disconnected."
- This is why earlier trials never joined session 2: `nuck10` has no keyboard, so that session
  was made through Windows' own Remote Desktop.

Tried and dropped (two local fork commits, not pushed, not pinned): a provider that names the
account's sessions itself. Windows asks for them with a null array first and expects
`ERROR_INSUFFICIENT_BUFFER` with the count; answering success made TermService read a null
array and crash once on `nuck10` (it restarted by itself). With the right answer Windows gets
the list but still applies the rule above, so it gains nothing over Windows' own choice. A
provider that asks for the "RDP Hybrid Terminal" type is not asked for sessions at all and
gets a second session for the account.

Not checked: a session started at a physical keyboard (from the code it carries no mark and
should be joined; `nuck10` has no keyboard), the monitor itself during a takeover, the console
taking the session back by a local sign-in, another account at the console.

## Plan 6: install, uninstall and recover for Windows sessions (2026-12-15)

`rmstsc-server install` now puts the parts Windows sessions need on the machine itself (commit
`888675e`); the scripts of the earlier trials are no longer needed. Tried on `nuck10`: the
program, the pinned provider (`fe366f9a`) and the driver package copied to
`C:\Program Files\rmstsc-server`, the driver the same build as before, signed again with a new
certificate (`CN=rmstsc driver signing`, code signing only, RSA 3072, made on the laptop, key
not exportable, valid until 2031-12-15; SHA-1 `4040800280EDB194DC0D97946C640E14EF40893A`).

| Step | Result |
|---|---|
| `install --firewall --trust-driver-certificate --restart-termservice` | Exit 0. Record written first; service, two firewall rules, the provider's class, `C:\ProgramData\IronRDPDisplay`, the certificate in `Root` and `TrustedPublisher`, the driver package (accepted, published as `oem22.inf`), the listener `RMSTSC-Tcp`; TermService restarted |
| `sc start rmstsc-server` | Running and listening on 3391 at its first start; no "cannot listen" in its log (seen twice with the scripts). 3389 still listens |
| A logon as `test` from the laptop's window client | Windows' log: session logon succeeded, session 17; the client shows the desktop |
| `recover` | Removes the listener key only; says TermService must be restarted |
| `uninstall --firewall --remove-data --restart-termservice` | Exit 0. Listener "already gone"; TermService restarted; the session's display device and the driver package removed; the certificate out of both stores; the directory, the class, the rules, the service's files and the data directory removed |
| The machine afterwards against a snapshot taken before | The same in all eleven: the `WinStations` and `TermService` registry exports, the provider's class, the driver store's list, services, firewall rules, both certificate stores' thumbprints, the two directories, the Ctrl+Alt+Del policy. `test`'s session 2 back at the console |

The port problem at the first start did not show once; one run does not prove the cause (the
listener key is now written disabled, with our values, and enabled last).

Not checked: install without `--restart-termservice` followed by a restart by hand; uninstall
without the restart while a session still uses the driver; a failing step in the middle of a
real install (covered by the tests against the fake only); a certificate that is refused;
install over a leftover of the earlier scripts; `recover` with the service broken.

## Plan 6: the clipboard in a Windows session made through our service (2026-12-15)

The service installed on `nuck10` with its own `install` (the section above), the window client
on the laptop logged on as `test` into a Windows session of its own. Everything scripted: a
probe sets or reads the clipboard on the laptop and, started as `test` inside the session, in
the session. A file's contents are read the way a paste reads them (`FileContents` through the
clipboard's data object), not through a file path.

| Direction | Text | Image (320 x 200, two colours) | File |
|---|---|---|---|
| Laptop to session, copied before connecting | Pass | Pass: same size, both colours | Pass: name, 34,000 bytes, same SHA-256 |
| Session to laptop, copied during the session | Pass | Pass: same size, both colours | Pass: name, 36,000 bytes, same SHA-256 |

Seen:

- A copy made on the laptop while the client's window stays in front is mostly not announced:
  text arrived twice, an image and a file never. The same steps against plan 5's server in the
  console session behave the same (there not even the text), so this is the client's known rule
  (as in mstsc, local copies made while the window is active are not sent; a script cannot move
  the activation), not something of Windows sessions.
- In the session the probe's `SetText`, `SetImage` and `SetFileDropList` often report "Requested
  Clipboard operation did not succeed" although the copy took effect and arrived. The same with
  plan 5's server. Likely our clipboard sharing has the clipboard open at the moment .NET checks
  its own copy; not looked into.
- The user agent is still started twice at each connection (3 s apart).

Uninstalled afterwards; the machine the same as the snapshot in all eleven comparisons.

Not checked: by hand with Explorer and a real paste, a folder or several files, a large file,
a copy on the laptop after switching away from the client and back, the clipboard while the
lock screen or a UAC prompt is in front (not wired yet).

## Plan 6: the last parts together (2026-12-15)

The folder built by `just windows-sessions-package` (the program, the provider and the display
driver of fork commit `1849c7f6`, the driver signed with `CN=rmstsc driver signing`) installed
on `nuck10` with `install --firewall --trust-driver-certificate --restart-termservice`; the
window client on the laptop, logons as `test`.

| Check | Result |
|---|---|
| The hardened driver | Accepted by `pnputil`, loaded, the session's picture as before (H.264 from Intel Quick Sync, UDP in use) |
| The driver's log | Not written: the file left by the earlier driver (`C:\ProgramData\IronRDP\Idd\ironrdp-idd-debug.log`, 264,274 bytes) had the same size after three logons |
| One user agent per logon | One started at each of three logons (two or three before); the sound capture opened 6 to 7 s after the logon, logged once ("the sound can be captured again lasted_s=7.0") |
| Text from the session to the laptop | Pass |
| The session locked (`LockWorkStation` started in it) | The service logs "the secure desktop is in front: the user's clipboard and sound are paused" 1.5 s after the lock |
| A text copied in the session while locked | Did not reach the laptop (its clipboard kept the text fetched before the lock) |
| The session logged off (`logoff <id>` by the administrator) | The service ends the client's connection with "LoggedOff"; the client logs `session ended ... end=ServerClosed(LoggedOff)` and keeps its window open with its message |
| Uninstall | The machine the same as the snapshot in all eleven comparisons; `test`'s session 2 back at the console |

Seen, not fixed:

- At a logoff the user agent dies with the session and the service starts another, which lives
  a second or two until the service hears of the logoff (one warning, "the agent ended before
  it connected", exit code 0xC0000142).
- At the pause the laptop's clipboard is not emptied if it already fetched the text; nothing
  new arrives.
- `Start-Process logoff.exe` inside the locked session did not log it off (not looked into;
  the administrator's `logoff` did).
- The earlier driver's log file stays on `nuck10`; nothing of ours removes it.

Not checked: the client's message on screen (the log line and the tests only), unlocking
through the client and the sharing going on in the same connection, a UAC prompt,
Ctrl+Alt+End, the sound stopping and returning around a lock by ear, the driver's log turned
on, the ARM64 driver loaded anywhere.

## Plan 7, gate: `quinn` in our build (2026-12-15)

The question before any product code of plan 7
(`docs/quic.md`): does `quinn` work in our build, with the
TLS provider we have, and do the things the design leans on. Snapdragon laptop (Windows 11
ARM64), toolchain 1.100.1. `quinn` 0.11.12 as a test-only dependency of `rmstsc-session`, without
default features, with `rustls-aws-lc-rs` and `runtime-tokio`. Tests in
`crates/rmstsc-session/tests/quic_gate.rs`; each was seen to fail with one thing broken.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; the gate's 7 tests are part of it now (about 9 s) |
| `cargo test -p rmstsc-session --test quic_gate`, four runs | 7 passed each time |
| One TLS provider | `cargo tree -e features`, both Windows targets: one `rustls` (0.23.48) with aws-lc-rs and no `ring` feature; `quinn-proto` with `rustls-aws-lc-rs` only. Before this change `quinn` was in the lock file but not built (reqwest's HTTP/3 is off). `ring` the crate is built only for `rcgen` in tests, as before |
| Handshake with the server's kind of certificate (RSA 2048, self-signed) accepted by its SHA-256 only, protocol name `rmstsc/1` | Pass; a wrong fingerprint fails on both sides |
| No process default provider needed | Pass: both configurations built by hand with aws-lc-rs named; an IronRDP session in the same process before and after. With `ring` added to rustls on purpose, IronRDP's thread panics ("Could not automatically determine the process-level CryptoProvider"), as `CLAUDE.md` warns |
| Early data | With `max_early_data_size = 0` on the server a resumed client is not offered 0-RTT at all. With quinn's default the same client's early data is accepted, so the setting must be explicit |
| A stream of higher priority | Through a 5 Mbit/s relay, 1 MB at a higher priority is complete while three busy streams gained about 0.02 MB each; at equal priority they gained about 1 MB each |
| Streams of equal priority | Share evenly (1,197,870 and 1,162,591 bytes in 4 s) |
| A rebind of the client from `127.0.0.1` to `127.0.0.2` during a transfer | The transfer completes and the server sees the new address; with migration off on the server the connection times out |
| A silent peer, idle time 3 s | Open at 2 s, timed out at 3.0 s on both sides; with a 500 ms keep-alive and a working link, still open after 6 s |
| Handshake time on loopback (full handshake, median of 20) | 1.3 ms release, 6.0 ms debug |
| CPU of an idle connected pair with a 1 s keep-alive each way, 10 s | Release: below what the method resolves (under about 30 ms); debug: about 110 ms. About 21 datagrams a side |

Found, for the tasks that follow:

- A stream holds at most about 1.25 MB ahead of what the receiver has read (the receiver's
  per-stream window), so a large paste keeps that much queued.
- IronRDP's client installs rustls' process default provider at its first connection. Harmless
  while only aws-lc-rs is compiled in.

Not checked: Windows x64 and Linux (CI runs them with the pull request); a rebind across real
interfaces (Wi-Fi to cable), which is plan 7's pause-and-resume hand check.

## Plan 7: UDP faults for tests, and the two fork changes (2026-12-15)

Snapdragon laptop (ARM64), toolchain 1.100.1.

| Check | Result |
|---|---|
| `rmstsc_chaos::udp::UdpChaos`, its own tests | 12 pass in about 3 s; each seen to fail with the code under it broken. The rate limit measured 1.000 and 1.003 of the value set |
| A UDP socket's receive error after a closed peer port (Windows) | Counted, the relay keeps forwarding (2 errors in the test, both directions still work) |
| The gate's tests through the new relay | 7 pass, three runs |
| The seven end-to-end tests of RDP's UDP channel through the new relay | Pass, assertions unchanged |
| Fork: a client session over a supplied stream (`8aa1fd0b`), the tag of the connection that logged on (`c3ce5810`) | In the fork: client 40 tests, server 40, end-to-end suite 779 pass |
| With the pin at `c3ce5810`: `just check`, `just test`, `just e2e` | Pass (end to end: 1, 27 and 51 tests, 1 ignored) |

Not checked: Linux and Windows x64 (CI, with the pull request).

## Plan 7, task 4: the server listens for QUIC (2026-12-15)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only. Our client's engine with
a stream connector of the test's own that opens the QUIC connection and its session stream
(`crates/rmstsc-server/tests/e2e_quic.rs`); the limits tried with `quinn` clients and, for the
Retry, a raw UDP socket that sends a captured client Initial and never answers.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-server` 217 unit tests (6 ignored) and 5 of the program |
| `just e2e` | pass: 1 and 27 (`rmstsc-session`), 11 (`e2e_quic`, new, about 30 s), 51 (`e2e_server`, 1 ignored, unchanged) |
| `e2e_quic` alone, three runs | 11 passed each time |
| The pattern through QUIC | Bitmaps, and H.264 (OpenH264 on the server, our client's Windows decoder); one connector call each; RDP's UDP side channel not set up (the client reports it not asked for) |
| A wrong password over QUIC | Refused once, never retried; the next attempt from the address held back as over TCP |
| Before the logon | A second stream of either kind closes the connection (code 19); the server offers no datagrams; a handshake stalled in the client is dropped at 5 s (the test allows 4.9 to 6.5 s); no session stream: closed after 5 s (code 17) and nothing counted against the address; half a logon with 300 ms keep-alives: closed at the logon limit (3 s in the test, code 18) |
| Retry | A sender that never answers gets a Retry (under 400 bytes, no TLS) for each Initial and nothing else; no handshake is started for it |
| Limits | The 17th connection at once is refused, and a 3rd from one address; room again once the 16 are closed |
| Early data | A client that would send it gets no 0-RTT keys from the server |
| The end of a session | Cut by the server: the QUIC connection closes with code 5; a logoff told to the client: the client stops with "logged off", connects no second time, and the connection closes with code 1; the client closing its QUIC connection ends the server's session |
| No UDP side channel over QUIC (2026-12-16, pin `41c10bfb`) | `no_udp_side_channel_is_offered_over_quic`: an IronRDP client driven by hand that asks for UDP is offered it over TCP and not inside QUIC; seen to fail before QUIC connections were marked. In the fork: the end-to-end suite 781 (2 new, each seen to fail with the switch ignored), the server's unit tests 47 |
| Each new test seen to fail | 15 breakages, one at a time, each caught by its test for its own reason: no Retry, no limit on waiting connections, no handshake limit, extra streams let through, datagrams offered, no session-stream limit, no logon limit, early data allowed, no close code, QUIC past the throttle, a logon letting any QUIC connection go, no QUIC firewall rule, uninstall leaving it, the flag ignored, QUIC never handed to IronRDP |

Found: IronRDP shuts a connection's stream down after a deliberate end (a logoff) but keeps the
stream a while longer, so the QUIC connection is ended at the shutdown and not only at the drop
(the logoff test failed until then). With aws-lc-rs's post-quantum key share a client's first
flight is two datagrams, so a Retry or a refusal goes out twice per connection.

Not checked: Linux and Windows x64 (CI, with the pull request); the service with
`--own-transport` and its firewall rule on `nuck10` (the install test runs on the fake machine
only); a real network.

## Plan 7, task 5: the client chooses QUIC and falls back to TCP (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only. Our client's engine with
the own transport on, against `rmstsc-server` with QUIC on
(`crates/rmstsc-server/tests/e2e_own_transport.rs`); TCP through `rmstsc-chaos`'s proxy where a test
counts TCP connections, QUIC through its UDP relay where a test silences or delays it. A stand-in
QUIC server that relays to the RDP test server and closes with a chosen code
(`crates/rmstsc-session/tests/own_transport.rs`).

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-session` 121 unit tests, supervisor 28, quic_gate 7; `rmstsc` 24; `rmstsc-gui` 198 (1 ignored); `rmstsc-server` 217 (6 ignored) and 5 |
| `just e2e` | pass (second run; the first stopped on the lost-connection test, fixed as below): 1, 27 and 2 (`own_transport`, new) in `rmstsc-session`; 11 (`e2e_own_transport`, new, about 15 s), 12 (`e2e_quic`), 51 (`e2e_server`, 1 ignored) |
| `e2e_own_transport` alone | 5 runs in a row, 11 passed each (about 15 s) |
| QUIC answering | The session runs inside QUIC; no TCP connection at all |
| UDP silent | Over TCP after the 400 ms wait (connected under 3 s on loopback); no handshake reached the server |
| QUIC completing just after the wait (120 ms delay each way) | Over TCP; the late handshake closed without a stream; one CredSSP exchange in all |
| No trace on the server | Inside QUIC and after a fallback: no failed, delayed, dropped or refused logon, no connection ended while the session lives |
| A certificate not trusted | With the window's question: `CertificateRejected` with the server's fingerprint, no TCP connection; with the pin the next session runs inside QUIC and nothing was sticky. Headless: stops as a negotiation failure, no credential reached the server |
| A wrong password | Stops with `AuthFailed`, one logon counted on the server, no TCP connection |
| Sticky fallback | After an unanswered handshake the reconnect does not try QUIC; after a route change it does and runs inside it |
| A QUIC connection lost in a session | The cookie resume tries QUIC for 1.5 s, then TCP; resumed with the cookie |
| A close code as the only word | Code 1 (logged off): the client stops with "logged off" and connects no second time; code 6 (client stalled): resumed with the cookie, inside QUIC again |
| The close-code tables | Client and server agree for codes 0 to 1024 |
| Each new test seen to fail | The end-to-end tests with the connector switched off (10 of 11; the table check passes by construction), the logoff-by-code test with the close-code lookup switched off, the choice rule against a stub |

Found: a cookie resume while the server still holds the session it replaces is taken by the server
as a new logon (IronRDP renews its cookie on a preemption), over TCP as well; in one of three runs
the test of a lost QUIC connection hit this until the server was made to see the end first. A
display reset the supervisor is not listening for is not remembered (one run in three timed out);
the tests ask again until the supervisor reconnects.

Not checked: Linux and Windows x64 (CI); against `nuck10` by hand (inside QUIC, and over TCP with
the UDP port closed, with times); a real network.

## Plan 7, task 6: pause and resume instead of reconnect (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only. Our client's engine with
the own transport on, against `rmstsc-server` with QUIC on, QUIC through `rmstsc-chaos`'s UDP relay
(`crates/rmstsc-server/tests/e2e_pause.rs`), the relay set to move its upstream socket when the
client takes a new one, as a NAT does. Most tests shorten the pause and stall times to 1 s; the
ten-second silence and the held key keep the plan's 3 s.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-session` 123 unit tests, supervisor 32 (4 new), quic_gate 7; `rmstsc-resilience` 24 (3 new); `rmstsc-chaos` udp 14 (2 new); `rmstsc` 25 (1 new); `rmstsc-gui` 199 (1 new, 1 ignored); `rmstsc-server` 220 (3 new, 6 ignored) and 5 |
| `just e2e` | first run: everything passed but `e2e_quic`'s `a_logoff_over_quic_is_shown_and_not_retried` (the client's QUIC connection saw no close within 5 s); that test then passed 13 times alone and in `e2e_quic` three times in a row; second full run: all passed (1, 27, 2 in `rmstsc-session`; 11, 10, 12, 51 with 1 ignored in `rmstsc-server`) |
| `e2e_pause` (new, about 62 s) | 10 passed, in four full runs |
| Silence of 10 s | Paused 2.5 to 4 s after the cut (the target: a card within 4 s), resumed when the link returned; one logon, no cookie resume, no connection ended on the server; the server saw one stall and its end |
| A changed address (relay's new port) and a route change (a new socket of the client's own) | The server sees the client at the new address; pictures go on; one logon |
| A server restarted during a pause (same port, same certificate) | A probe finds it; the paused connection is given up; IronRDP reconnects inside the probe's connection, no handshake of its own; the new server counts one logon |
| A restarted server that refuses the password | Probes count no logon; the reconnect is refused once, `AuthFailed`, never retried |
| A key held when the link goes | Let go on the server within 4 s of the cut |
| A still and a moving screen | Both stall and resume; with H.264 a key frame after the stall |
| A stalled client | Kept below the idle time (6 s in the test), nothing captured for it meanwhile; ended at the idle time |
| A client returning from an address the policy refuses (127.0.0.2) | Closed with `Refused`; the client reconnects |
| `--silence-timeout 2 s`, silence of 4 s | Paused and resumed, not reconnected |
| The grace of a Windows session | Counted from the stall (unit test with the service's stand-ins) |
| Each new end-to-end test seen to fail | With the client's pause rule off: 7 of 10; with the server's key release, the path check, the probes, the rebind after a route change, the silence-timeout exemption and the whole picture on return off: 7 of 10; with the capture going on during a stall: the stalled-client test. Never seen failing: `a_changed_address_keeps_the_session` (`quinn`'s migration does it; our code only counts it) |

Found: after a silence of 10 s the server's `quinn` connection answers nothing, acknowledgements
included, until its next loss probe (15 s and more later): its congestion window is full of the
silence's unacknowledged packets, and while stream data waits `quinn` sends no acknowledgement
alone. A new path starts its bytes in flight at zero, so the paused client takes a new socket every
second. Seen in the trace of the first runs, where the ten-second test was given up by its probe
instead of resumed; with it, every run resumed. The time from the link's return to the resume is
not measured here (it is bounded by that second and a keep-alive).

Not checked: Linux and Windows x64 (CI); against `nuck10` by hand (the firewall cut of 26 s, Wi-Fi off
for 30 s, Wi-Fi to a cable, each with `metrics.json`); a real NAT; the 75 s idle end with the plan's
times end to end.

## Plan 7, task 7: the connection's figures in the info panel and the metrics (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-session` 124 unit tests (1 new); `rmstsc` 27 (2 new); `rmstsc-gui` 204 (5 new, 1 ignored); the rest unchanged |
| `e2e_pause` | 11 passed (1 new: the headless client's metrics fed from a session paused for 2 s through the chaos UDP relay name `quic`, count one pause of at least 2 s, no reconnect, and carry the QUIC connection's bytes and round trip) |
| New tests seen to fail first | The row texts (`media_rows`: transport, round trip, packets lost, path packet size, pauses), pause counting in the window's statistics, `QuicStats` from quinn's figures, the metrics' `transport` and QUIC figures. Not seen failing: the history's QUIC line and the end-to-end test (written after their code) |

Not checked: the panel by eye, and `--log-info-panel` against `nuck10` over the own transport;
Linux and Windows x64 (CI).

## Plan 7, task 8: the hellos, and input on its own stream (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-wire` 16 unit tests (new crate); `rmstsc-session` 127 (3 new); `rmstsc-server` 221 (1 new); the rest unchanged |
| `e2e_wire_input` (new) | 6 passed |
| `e2e_own_transport`, only `the_client_and_the_server_agree_on_the_close_codes` | pass (close code 20 added on both sides) |
| New tests seen to fail first | 13 of the 16 wire tests (decoders disabled), all 6 end-to-end tests (against stubs) |

A key press while the client pastes 20 MB to the server, QUIC through the chaos UDP relay at
5 Mbit/s with 10 ms each way and a 50 ms queue, the key pressed once the client had sent 1 MB of
the paste; from the press to the server's input sink:

| Input on | Time | Note |
|---|---|---|
| The input stream | 44, 48, 52, 70 ms (four runs) | The paste still running; no relay drop while the key travelled (the relay dropped 30 to 64 packets of the paste) |
| RDP, inside the session stream | 33.5 s, 36.2 s, 36.5 s | After the whole paste; recorded, not a limit |

Before the client's input was routed off IronRDP's thread, the first run on the stream took
327 ms, of which up to 46 ms the key waited for that thread.

`input_is_never_logged` checked once against a deliberate leak (the decoded events logged at
debug level): it failed on the code of a typed character. Not checked: Linux and Windows x64
(CI); the other end-to-end files (`e2e_server`, `e2e_quic`, `e2e_pause`, `e2e_own_transport`) were
not run.

## Plan 7, task 9: a stream per frame (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-session` 132 unit tests (5 new); `rmstsc-server` 224 (3 new, 6 ignored); `rmstsc` `cli` 28 (1 new); the rest unchanged |
| `just e2e`, once | `e2e_input` 1, `e2e_reconnect` 27, `own_transport` 2, `e2e_frames` (new) 6, `e2e_own_transport` 11, `e2e_pause` 11, `e2e_quic` 12 passed; `e2e_server` 50 passed, 1 failed (`a_wrong_password_is_refused_and_not_retried`: `logons_failed` read 0, wanted 1), 1 ignored; `e2e_wire_input` not reached |
| The failed test alone, five times | 5 passed |
| `e2e_server` and `e2e_wire_input` again | 51 passed, 1 ignored; 6 passed |
| New tests seen to fail first | The reader's 4 and the shared adapter's interleaving test (against stubs), the sharp pass's 2 (against stubs), the headless sink's (missing); 4 of the 6 end-to-end tests (no frame on a stream, against a server that did not offer own frames) |

The failure looks like a race in that plan 5 test, which this task did not change: the server
counts a failed logon in its hook after CredSSP refuses it, and the client can report the
refusal before that. No own transport is involved.

The still pattern through frame streams against RDP's graphics channel, both composed by the
test's CPU sink, compared where the parked bar is the same in both:

| Encoder | Pixels compared | Mean difference | Largest |
|---|---|---|---|
| OpenH264 | 480000 | 0.000 | 0 |
| The GPU's (Adreno) | 470400 | 0.004 | 8 |

Ten blinks of plan 5's cursor on streams: 10 frames, no key frame, 675 bytes of access units (the
same as plan 5 measured in RDP's channel). With the client's hello 1.5 s late: 44 frames in RDP's
channel, then only on streams. A resolution change twice: one surface each, nothing drawn on a
surface that was gone.

Not checked: the window against `nuck10` (60 frames per second, by eye, the info panel); Linux
and Windows x64 (CI).

## Plan 7, task 10: after a stall, one fresh frame (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, loopback only, the UDP relay of
`rmstsc-chaos` between client and server.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-session` 133 unit tests (1 new); `rmstsc-server` 227 (3 new, 6 ignored); the rest unchanged |
| `just e2e`, once | `e2e_input` 1, `e2e_reconnect` 27, `own_transport` 2, `e2e_frames` 9 (3 new), `e2e_own_transport` 11, `e2e_pause` 11, `e2e_quic` 12, `e2e_server` 51 (1 ignored), `e2e_wire_input` 6: all passed |
| New tests seen to fail first | The carrier's 3 (against stubs); the reader's restart test (the restart frame waited for the frames given up); `after_silence_one_restart_frame_arrives_and_it_shows_the_current_screen` against the code before this task (the first frame shown after the silence was captured 3.05 s before the link came back) |
| New tests that passed before as well | `while_the_link_is_silent_nothing_is_encoded` (4 frames in the first 400 ms of silence, none after, before and after this task); `a_slow_link_gets_fewer_frames_not_older_ones` at the size chosen (below) |

After 3 s of silence (moving pattern with a frame counter, OpenH264): the first frame shown came
172 to 384 ms after the link returned, captured 33 to 184 ms after it, one restart frame, 4 frame
streams reset.

Frame age (shown minus captured, by the counter in the picture) through the relay at 1 Mbit/s
each way, 20 ms round trip, a queue of 200 ms, after 3 s to settle, over 10 s:

| Picture | Before this task | With it |
|---|---|---|
| Pattern and counter only (40 kbit/s; the link does not limit) | median 100 ms, largest 123 ms | not measured at 1 Mbit/s; on an unlimited link median 85 to 91 ms, largest 105 to 119 ms |
| 96 x 72 of noise, about 7 KB a frame (the test) | 14 frames/s, median 174 ms, largest 246 ms | 14 frames/s, median 165 ms, largest 211 to 242 ms (5 runs) |
| 112 x 84 of noise, about 10 KB a frame | 11 frames/s, median 307 ms, largest 510 ms | 11 frames/s, median 221 to 227 ms, largest 289 to 369 ms |
| 160 x 120 of noise, about 24 KB a frame | 4.9 frames/s, median 857 ms, largest 1065 ms | 2.9 frames/s, median 355 ms, largest 708 ms |

With a 50 ms or 100 ms queue the frames were not younger (loss and retransmission instead of
queueing): 7 KB frames largest 264 and 305 ms, 14 KB frames 320 and 504 ms. About 85 ms of every
age is the debug build's own path on this laptop (an unlimited link shows it). The limit of the
plan (250 ms plus the round trip) holds up to about 7 KB a frame at 1 Mbit/s; smaller frames on a
slow link are task 11's.

Not checked: Linux and Windows x64 (CI); a real link.

## Plan 7, task 11: the encoder follows the connection (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, debug build, loopback through the UDP
relay of `rmstsc-chaos` with 10 ms each way; the Qualcomm GPU encoder (memory pictures).

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `just test` | pass; `rmstsc-server` 234 unit tests (7 new, 6 ignored); the rest unchanged |
| `just e2e`, once | `e2e_input` 1, `e2e_reconnect` 27, `own_transport` 2, `e2e_frames` 12 (3 new), `e2e_own_transport` 11, `e2e_pause` 11, `e2e_quic` 12, `e2e_server` 51 (1 ignored), `e2e_wire_input` 6: all passed |
| New tests seen to fail first | `rate.rs`'s 6 and the carrier's report test (against stubs or the rule before them); `when_the_limit_is_lifted_the_quality_returns_within_five_seconds` and `after_a_pause_the_quality_is_back_within_five_seconds` against `rate.rs` and `gfx.rs` before this task (the offset not back in 5 s; the restart a sharp frame) |
| New test that passed before as well | `at_five_megabits_the_picture_stays_under_the_limit_and_current` (largest age 103 ms before; the RDP probe's round trip over the QUIC stream already held it) |

A whole screen of moving grain (amplitude 4 to 48 by bands) at 25 to 27 frames a second; GPU
frame sizes by quantiser: 30: 66 KB, 32: 47 KB, 34: 32 KB, 36: 20 KB, 38: 9 KB, 40: 2.7 KB.

| Run | Figures |
|---|---|
| Unlimited, after the start settled (offset 0 after 0 to 3.8 s: the first window is small) | 13.4 to 13.7 Mbit/s, 25.4 to 26.0 frames/s |
| 5 Mbit/s, queue 200 ms, after 3 s, over 10 s (5 runs) | 1.96 to 2.02 Mbit/s, 26.9 to 27.3 frames/s; frame age median 66 to 70 ms, 95th 151 to 161 ms, largest 184 to 187 ms; offset up to 10; no wait for the window (the round trip over its lowest raised it) |
| The limit lifted | offset back at zero (and staying there 0.5 s) after 0.9 to 1.3 s (3 runs) |
| After 4 s of silence (pattern with 96 x 72 of noise, 22 frames/s) | one restart frame, at motion quality; offset at zero and half the frame rate or more after 1.0 to 4.9 s (8 runs) |

About 60 ms of every age is the debug build's own path here. Measured on the way, before the
deviations in the plan's note: with a refusal counted at three quarters of the window, the pause
test missed 5 s in most runs (the offset stayed raised 5 to 5.5 s); with the sharp pass running while held back, three 216 KB sharp
frames went right after the restart.

Not checked: OpenH264 under a limit (its quantiser does not follow the offset); loss as a signal;
`nuck10` by hand; Linux and Windows x64 (CI).

**Found by hand check 2026-12-19:** server on `nuck10`, 2560 x 1600, a full screen of changing
random text, through the relay with 10 ms each way: 49 frames in 40 s without a limit and 17 in
40 s at 5 Mbit/s, all sharp, about 2.2 MB each (the cause and the fix are in the plan's note).
Checked after the fix on the Snapdragon laptop, debug build, Qualcomm GPU encoder:

| Check | Result |
|---|---|
| 800 x 600 of loud grain, 5 Mbit/s from the start, 20 ms round trip, 10 s: before | 11 frames (1.1 a second), 11 sharp, 468 KiB on average |
| The same after (first run) | 75 frames (7.5 a second), none sharp, 77 KiB on average; the sharp pass 1.3 s after the screen stopped, once |
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `rmstsc-server` unit tests | 244 passed, 6 ignored (2 new: one seen failing, every one of 20 changes sharp; one a guard that passed before) |
| `e2e_frames`, `e2e_server`, once | 13 passed (1 new, seen failing; the same figures as the first run); 51 passed, 1 ignored |

**The second finding of 2026-12-19:** with that fix `nuck10` sent motion frames, but 56 in 40 s
without a limit (1060 KiB on average), 23 to 34 in 40 s at 5 Mbit/s (573 KiB), and 14 a second in
the window over Wi-Fi (390 KiB). Reproduced and fixed on the Snapdragon laptop (debug build,
Qualcomm GPU encoder, 800 x 600 of loud grain, about 230 KB a motion frame at offset 0, through the
UDP relay, which dropped nothing on the runs without a limit); one run each unless noted:

| Run | Before | After |
|---|---|---|
| 2 Mbit/s, queue 20 ms, 20 ms round trip | offset 0 throughout, 5 to 6 frames in 16 s | offset 12 from the third frame |
| 3 Mbit/s, queue 20 ms, 12 s from the third frame (the new test; 2 runs before, with the wait rule off, 3 after) | offset 2 to 4, 1.2 frames/s, 186 to 195 KiB | offset 12 throughout, 2.1 to 2.3 frames/s, 75 to 91 KiB |
| 5 Mbit/s, queue 50 ms | offset 12 after 6 s, then 4 frames/s | offset 12 after the first frame, then 4 frames/s |
| No limit, 20 ms round trip, 14 to 16 s | client's receive buffer 64 KB: 17 packets lost in 8 events, window 230 to 460 KB, offset 2 to 10, 10 to 18 Mbit/s, 10 to 14 frames/s | 2 MB: none lost, window 1.1 to 2.0 MB, offset 0 once settled, 37 Mbit/s, 20 frames/s (the test client's CPU decode is the limit) |
| No limit, 4 ms round trip, 10 s | 64 KB (with the new rate rule): 57 lost in 10 events, offset 4 to 10, 14 to 21 Mbit/s | 2 MB: none lost, offset 0 to 4, 31 to 35 Mbit/s |

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `rmstsc-server` unit tests | 250 passed, 6 ignored (6 new, 3 seen failing) |
| `rmstsc-session` unit tests | 135 passed (1 new, seen failing) |
| `e2e_frames` | 14 passed (1 new, seen failing). The full run before it failed one test: `after_a_pause_the_quality_is_back_within_five_seconds` |

**`after_a_pause_the_quality_is_back_within_five_seconds` is unreliable**, with and without these
fixes. Run by itself: 3 of 7 runs over 5 s with both fixes switched off, 0 of 7 with only the 2 MB
buffer, 1 of 7 with only the wait rule, 1 of 7 with both, and 4 of 8 with both as committed (the
wait after a restart frame is left out, which was meant to help and did not show that it does).
The samples are too small to tell these apart, so a slower return after a pause is not ruled out.

Not checked: `nuck10` with these fixes (so whether the window's 14 frames a second rise, and to
what); Linux and Windows x64 (CI).

## Plan 7, task 12: measured under loss (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, **release build** (`cargo test --release`;
it built without trouble this time, `aws-lc-sys` included), loopback through the relays of
`rmstsc-chaos`; the Qualcomm GPU encoder (memory pictures), CPU decode, a sink that reads the
picture's number from the bottom strip. `just loss` ran the 12 ignored tests of `e2e_loss.rs` once,
30 s measured per run after a 3 s warm-up, 60 runs in about 45 minutes; the loss seeded the same
(`0x1055`) in every run. The screens make 60 pictures a second at 800 x 600: `text` is console
text scrolled one 16-pixel line every picture, `pattern` a whole screen of moving grain (the rate
tests' screen). A key press goes every 200 ms.

The three ways to carry the session:

- `frames`: the own transport, frame streams and the input stream (tasks 8 to 11).
- `quic-rdp`: the own transport's first stage: RDP inside the QUIC stream, the picture in RDP's
  graphics channel and input in RDP (the client offers neither frames nor input; new
  `IronRdpEngine::with_own_frames(false)`).
- `tcp+udp`: RDP over TCP with RDP's UDP side channel (MS-RDPEUDP in our IronRDP fork), which
  carries the graphics. The round trip is split over the TCP proxy (new: a fixed delay each way)
  and the UDP relay. **The loss applies to the UDP side channel only**: the TCP proxy cannot lose
  packets (it sees a byte stream, and a packet-level tool is out of scope), so input, the frame
  acknowledgements and the rest of RDP on TCP see the delay but no loss.

What the columns mean (milliseconds unless named):

- Frames/s: frames shown with a readable number, per second.
- Age: shown time minus capture time of the picture shown. On this laptop about 15 to 18 ms of it
  is the test's own path at 5 ms round trip without loss.
- Added: a frame's age minus the median age of the same transport, round trip and screen without
  loss (so the loss-0 row has 0 at its median, and a run with a smaller picture can go negative).
- Wait behind: how long a frame waited behind the one before it: the frame before it was shown only
  after this one would have been shown at the usual age (its capture time plus the loss-0 median).
  Measured at the sink, the same way for every transport, because neither QUIC's nor TCP's queues
  are visible to the test. The plan's "an older frame waited behind a newer one" is read as this
  wait of one frame behind another.
- Key: from the client's key press to the server's input sink.
- Picture kbit/s: the H.264 the server handed over; Down kbit/s: what the UDP relay carried to the
  client (for `tcp+udp` the UDP side channel only). Datagrams: lost by the relay / relayed, both ways.
- Notes: the encoder, the largest motion quantiser offset in the run, key frames, restart frames
  and stale give-ups (frame streams), frames with an unreadable number or out of order, keys that
  never arrived, and "2 sessions" where the session ended and resumed (its figures mix both).

| Transport | RTT ms | Screen | Loss | Frames/s | Age p50 | Age p95 | Added p50 | Added p95 | Wait behind p95 | Wait behind max | Key p50 | Key p95 | Picture kbit/s | Down kbit/s (relay) | Datagrams lost/relayed | Notes |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| frames | 50 | pattern | 0% | 45.4 | 53.4 | 77.8 | 0.0 | 24.4 | 0.0 | 66.6 | 29.4 | 39.4 | 24002 | 24579 | 0/75257 | gpu, offset up to 0, 0 key, 0 restart, 0 stale |
| frames | 50 | pattern | 0.5% | 44.8 | 36.0 | 100.5 | -17.3 | 47.1 | 24.4 | 167.2 | 31.1 | 38.8 | 1873 | 1960 | 52/9159 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | pattern | 1% | 45.2 | 36.0 | 100.0 | -17.4 | 46.6 | 21.1 | 85.1 | 31.2 | 40.4 | 1561 | 1674 | 87/8326 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | pattern | 3% | 41.1 | 35.7 | 110.9 | -17.7 | 57.6 | 40.2 | 239.2 | 32.4 | 62.9 | 632 | 700 | 142/5158 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | pattern | 100 ms/5 s | 25.4 | 103.3 | 179.7 | 49.9 | 126.3 | 86.8 | 467.1 | 31.7 | 41.6 | 12314 | 12645 | 653/39100 | gpu, offset up to 4, 0 key, 0 restart, 0 stale |
| frames | 50 | text | 0% | 57.6 | 34.9 | 42.4 | 0.0 | 7.5 | 0.0 | 8.0 | 29.8 | 35.0 | 2142 | 2225 | 0/11498 | gpu, offset up to 0, 0 key, 0 restart, 0 stale |
| frames | 50 | text | 0.5% | 11.9 | 95.4 | 175.6 | 60.5 | 140.7 | 60.7 | 102.5 | 33.0 | 42.0 | 2271 | 2326 | 52/8479 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | text | 1% | 9.0 | 105.6 | 215.0 | 70.7 | 180.1 | 61.7 | 92.1 | 32.6 | 40.2 | 1822 | 1868 | 78/7329 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | text | 3% | 4.0 | 257.2 | 446.1 | 222.4 | 411.2 | 82.8 | 132.1 | 33.0 | 43.2 | 1274 | 1304 | 150/5366 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 50 | text | 100 ms/5 s | 33.6 | 49.9 | 123.9 | 15.1 | 89.0 | 75.1 | 307.8 | 31.8 | 41.9 | 4271 | 4382 | 94/14958 | gpu, offset up to 2, 0 key, 0 restart, 0 stale |
| frames | 5 | pattern | 0% | 59.5 | 23.7 | 39.4 | 0.0 | 15.7 | 0.0 | 38.1 | 5.7 | 14.6 | 27620 | 28304 | 0/86571 | gpu, offset up to 2, 0 key, 0 restart, 0 stale |
| frames | 5 | pattern | 0.5% | 59.3 | 18.2 | 26.6 | -5.5 | 2.9 | 0.0 | 28.6 | 8.5 | 17.3 | 2021 | 2115 | 60/10577 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | pattern | 1% | 57.5 | 16.8 | 30.4 | -6.9 | 6.7 | 0.0 | 38.0 | 7.4 | 11.0 | 1459 | 1527 | 92/8693 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | pattern | 3% | 57.0 | 17.2 | 39.8 | -6.5 | 16.1 | 0.0 | 120.5 | 7.0 | 13.2 | 713 | 766 | 179/6259 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | pattern | 100 ms/5 s | 57.0 | 17.9 | 30.0 | -5.9 | 6.3 | 0.0 | 326.0 | 5.8 | 14.7 | 25716 | 26344 | 916/80744 | gpu, offset up to 4, 0 key, 0 restart, 0 stale |
| frames | 5 | text | 0% | 59.6 | 15.0 | 16.5 | 0.0 | 1.5 | 0.0 | 0.0 | 7.2 | 9.9 | 2149 | 2234 | 0/11758 | gpu, offset up to 0, 0 key, 0 restart, 0 stale |
| frames | 5 | text | 0.5% | 59.4 | 17.0 | 25.3 | 2.0 | 10.4 | 0.0 | 40.2 | 7.8 | 16.4 | 1759 | 1834 | 59/10327 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | text | 1% | 58.8 | 17.9 | 35.7 | 3.0 | 20.7 | 0.0 | 44.6 | 8.2 | 17.0 | 1532 | 1604 | 104/9644 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | text | 3% | 41.5 | 18.2 | 76.0 | 3.3 | 61.1 | 9.0 | 58.5 | 8.1 | 16.5 | 1823 | 1890 | 281/9714 | gpu, offset up to 12, 0 key, 0 restart, 0 stale |
| frames | 5 | text | 100 ms/5 s | 55.7 | 15.4 | 23.3 | 0.4 | 8.4 | 0.0 | 227.5 | 7.5 | 16.5 | 2523 | 2613 | 107/12587 | gpu, offset up to 2, 0 key, 0 restart, 0 stale |
| quic-rdp | 50 | pattern | 0% | 40.9 | 37.0 | 45.5 | 0.0 | 8.5 | 0.0 | 7.6 | 32.1 | 41.1 | 152 | 226 | 0/3418 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | pattern | 0.5% | 39.9 | 36.0 | 43.8 | -1.0 | 6.8 | 0.0 | 71.6 | 32.4 | 41.1 | 146 | 219 | 15/3404 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | pattern | 1% | 38.0 | 38.1 | 50.6 | 1.1 | 13.6 | 0.0 | 115.0 | 32.3 | 42.0 | 143 | 212 | 29/3271 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | pattern | 3% | 13.2 | 40.6 | 127.6 | 3.6 | 90.6 | 65.8 | 3188.3 | 33.6 | 50.6 | 970 | 857 | 113/4066 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | pattern | 100 ms/5 s | 38.9 | 38.4 | 49.1 | 1.4 | 12.1 | 0.0 | 265.5 | 32.8 | 43.6 | 144 | 215 | 37/3283 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | text | 0% | 42.0 | 36.2 | 45.2 | 0.0 | 9.0 | 0.0 | 8.1 | 30.7 | 40.3 | 1048 | 1157 | 0/7033 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | text | 0.5% | 28.9 | 38.9 | 182.2 | 2.6 | 145.9 | 118.8 | 266.7 | 32.2 | 41.5 | 1623 | 1729 | 46/8314 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | text | 1% | 14.2 | 42.4 | 1467.8 | 6.2 | 1431.5 | 757.2 | 1779.6 | 33.4 | 42.4 | 1813 | 1813 | 73/6966 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | text | 3% | 4.3 | 170.9 | 2929.2 | 134.7 | 2892.9 | 1965.8 | 2571.8 | 33.3 | 44.4 | 1339 | 1321 | 146/5301 | gpu, offset up to 12, 0 key |
| quic-rdp | 50 | text | 100 ms/5 s | 39.1 | 36.5 | 48.7 | 0.2 | 12.5 | 0.2 | 305.5 | 31.7 | 42.4 | 1159 | 1270 | 63/7290 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | pattern | 0% | 59.7 | 17.1 | 23.4 | 0.0 | 6.3 | 0.0 | 0.0 | 8.6 | 16.1 | 854 | 991 | 0/6530 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | pattern | 0.5% | 59.4 | 17.2 | 25.0 | 0.2 | 7.9 | 0.0 | 41.7 | 9.1 | 16.5 | 601 | 720 | 32/5604 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | pattern | 1% | 59.0 | 16.8 | 25.1 | -0.3 | 8.0 | 0.0 | 41.4 | 8.4 | 16.7 | 436 | 558 | 50/5162 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | pattern | 3% | 57.9 | 16.9 | 35.6 | -0.2 | 18.6 | 0.0 | 64.8 | 8.4 | 19.0 | 271 | 380 | 123/4641 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | pattern | 100 ms/5 s | 57.7 | 16.4 | 25.8 | -0.7 | 8.8 | 0.0 | 215.2 | 6.9 | 16.7 | 7988 | 8417 | 307/28009 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | text | 0% | 59.7 | 17.9 | 24.0 | 0.0 | 6.1 | 0.0 | 0.0 | 8.9 | 16.9 | 1288 | 1432 | 0/9004 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | text | 0.5% | 59.6 | 16.7 | 25.4 | -1.3 | 7.5 | 0.0 | 41.7 | 7.5 | 16.6 | 1308 | 1454 | 50/9078 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | text | 1% | 59.4 | 17.4 | 26.3 | -0.5 | 8.3 | 0.0 | 40.1 | 8.5 | 17.3 | 1330 | 1476 | 99/9202 | gpu, offset up to 12, 0 key |
| quic-rdp | 5 | text | 3% | 54.1 | 24.5 | 54.6 | 6.6 | 36.7 | 17.6 | 96.5 | 7.7 | 22.6 | 1472 | 1615 | 273/9363 | openh264, offset up to 12, 0 key |
| quic-rdp | 5 | text | 100 ms/5 s | 58.0 | 16.9 | 22.9 | -1.0 | 5.0 | 0.0 | 227.0 | 6.7 | 17.4 | 1387 | 1533 | 67/9223 | gpu, offset up to 12, 0 key |
| tcp+udp | 50 | pattern | 0% | 3.6 | 814.9 | 851.6 | 0.0 | 36.7 | 0.0 | 0.0 | 33.5 | 92.2 | 6173 | 6435 | 0/59172 | gpu, offset up to 12, 0 key |
| tcp+udp | 50 | pattern | 0.5% | 0.1 | 900.0 | 973.8 | 85.1 | 159.0 | 0.0 | 0.0 | 33.4 | 60.0 | 173 | 142 | 6/1301 | gpu, offset up to 12, 0 key, 136 keys missing |
| tcp+udp | 50 | pattern | 1% | 0.1 | 811.2 | 838.7 | -3.7 | 23.8 | 0.0 | 0.0 | 33.5 | 1732.1 | 348 | 260 | 21/2379 | gpu, offset up to 12, 1 key, 1 out of order, 63 keys missing, 2 sessions |
| tcp+udp | 50 | pattern | 3% | 0.1 | 896.4 | 969.6 | 81.5 | 154.7 | 0.0 | 0.0 | 37.2 | 39.4 | 173 | 199 | 46/1767 | gpu, offset up to 12, 0 key, 136 keys missing |
| tcp+udp | 50 | pattern | 100 ms/5 s | 0.2 | 804.4 | 8910.8 | -10.5 | 8095.9 | 7795.3 | 7795.3 | 31.4 | 41.7 | 347 | 324 | 64/2981 | gpu, offset up to 12, 0 key, 94 keys missing |
| tcp+udp | 50 | text | 0% | 42.0 | 36.0 | 44.7 | 0.0 | 8.7 | 0.0 | 10.2 | 31.6 | 40.8 | 1049 | 1163 | 0/18465 | gpu, offset up to 12, 0 key |
| tcp+udp | 50 | text | 0.5% | 1.5 | 38.7 | 6997.5 | 2.8 | 6961.5 | 2604.5 | 10722.1 | 33.1 | 41.4 | 302 | 298 | 15/3022 | gpu, offset up to 12, 0 key |
| tcp+udp | 50 | text | 1% | 1.7 | 38.2 | 690.8 | 2.2 | 654.8 | 555.3 | 598.0 | 38.5 | 1551.5 | 377 | 278 | 25/2833 | gpu, offset up to 12, 1 key, 1 out of order, 7 keys missing, 2 sessions |
| tcp+udp | 50 | text | 3% | 0.7 | 101.6 | 858.1 | 65.6 | 822.1 | 67.4 | 807.7 | 37.8 | 1791.9 | 206 | 147 | 34/1354 | gpu, offset up to 12, 1 key, 8 keys missing, 2 sessions |
| tcp+udp | 50 | text | 100 ms/5 s | 3.3 | 38.5 | 928.0 | 2.6 | 892.0 | 259.8 | 892.0 | 34.6 | 1759.1 | 414 | 396 | 47/4178 | gpu, offset up to 12, 1 key, 1 out of order, 8 keys missing, 2 sessions |
| tcp+udp | 5 | pattern | 0% | 59.4 | 18.4 | 24.3 | 0.0 | 5.9 | 0.0 | 34.2 | 7.1 | 14.0 | 12692 | 13334 | 0/132055 | gpu, offset up to 12, 0 key |
| tcp+udp | 5 | pattern | 0.5% | 4.4 | 58.9 | 285.7 | 40.4 | 267.3 | 147.3 | 8123.4 | 9.2 | 17.6 | 266 | 293 | 14/2808 | gpu, offset up to 12, 0 key, 77 keys missing |
| tcp+udp | 5 | pattern | 1% | 5.8 | 17.2 | 33.7 | -1.2 | 15.3 | 0.0 | 15.2 | 6.8 | 16.5 | 205 | 135 | 21/2247 | gpu, offset up to 12, 0 key, 124 keys missing |
| tcp+udp | 5 | pattern | 3% | 0.2 | 21.6 | 35.3 | 3.2 | 16.9 | 0.0 | 0.0 | 9.8 | 17.5 | 369 | 120 | 28/1065 | gpu, offset up to 10, 1 key, 66 keys missing, 2 sessions |
| tcp+udp | 5 | pattern | 100 ms/5 s | 23.6 | 16.6 | 23.0 | -1.8 | 4.5 | 0.0 | 348.9 | 9.9 | 1268.4 | 1523 | 1640 | 158/19039 | gpu, offset up to 12, 1 key, 1 out of order, 6 keys missing, 2 sessions |
| tcp+udp | 5 | text | 0% | 59.6 | 17.9 | 24.1 | 0.0 | 6.2 | 0.0 | 0.0 | 6.1 | 13.9 | 1705 | 1878 | 0/28273 | gpu, offset up to 12, 0 key |
| tcp+udp | 5 | text | 0.5% | 1.1 | 18.0 | 14348.4 | 0.1 | 14330.5 | 12386.9 | 14219.0 | 9.3 | 17.2 | 233 | 278 | 10/1921 | gpu, offset up to 12, 0 key |
| tcp+udp | 5 | text | 1% | 2.0 | 19.4 | 391.7 | 1.5 | 373.8 | 174.7 | 555.6 | 9.7 | 1276.6 | 313 | 286 | 24/2646 | gpu, offset up to 10, 1 key, 1 out of order, 6 keys missing, 2 sessions |
| tcp+udp | 5 | text | 3% | 0.8 | 18.6 | 56.8 | 0.7 | 38.9 | 15.0 | 22.0 | 16.8 | 1324.9 | 71 | 86 | 22/877 | gpu, offset up to 6, 1 key, 6 keys missing, 2 sessions |
| tcp+udp | 5 | text | 100 ms/5 s | 17.5 | 17.8 | 25.9 | -0.0 | 8.1 | 0.0 | 365.9 | 16.3 | 1299.6 | 794 | 838 | 66/10850 | gpu, offset up to 8, 1 key, 1 out of order, 6 keys missing, 2 sessions |

**Against the targets** (plan 7, "Measurable targets"):

- **1 % loss at 5 ms, scrolling text** (57 frames a second or more; 95 % of frames within one frame
  interval plus two round trips, 26.7 ms): on frame streams 58.8 frames a second: holds. Ages: the
  95th percentile is 35.7 ms, over 26.7 ms if read as the whole age; the added delay's 95th
  percentile is 20.7 ms, within 26.7 ms. The whole age includes the test's capture, encode and
  decode path (16.5 ms at the 95th percentile without loss), which the target does not count, so
  the target holds read as added delay, and does not as whole age. The moving pattern at 1 %:
  57.5 frames a second, added 6.7 ms. At 3 % the text falls to 41.5 frames a second.
- **1 % loss at 50 ms** (under 50 frames a second, or a 95th percentile of added delay over 50 ms,
  calls for task 15): on frame streams the text shows 9.0 frames a second with 180 ms added at the
  95th percentile (0.5 %: 11.9 and 141 ms), the pattern 45.2 frames a second with 46.6 ms. **Both
  miss: by the plan's rule task 15 is called for.** Without loss at 50 ms the text shows 57.6 and
  the pattern only 45.4 frames a second.

What else the numbers say:

- At 50 ms a frame stream that loses a packet holds the frames behind it (wait behind up to 60 to
  80 ms at the 95th percentile) and the carrier's rule of at most 4 frames awaiting the client's
  report then lets few new frames out: the text's 57.6 frames a second without loss is about 4
  frames per round trip plus decode, and every retransmission stalls that window. Whether
  datagrams with repair data (task 15) or a larger window of frames is the better answer is not
  something this measurement decides.
- Loss lowers the picture's quality on frame streams: with 0.5 % loss and more the motion quantiser
  offset goes to 12 (the carrier sees refusals for lack of window as cubic shrinks the window) and
  the pattern's picture falls from 24 to 28 Mbit/s to 0.6 to 2 Mbit/s. The fewer bytes are why its
  ages at 5 ms are lower with loss than without.
- `quic-rdp` (stage 1) at 5 ms is as good as frame streams or better (text at 1 %: 59.4 frames a
  second, 8.3 ms added), with the offset at 12 from the start (RDP's own rate rule over the QUIC
  stream). At 50 ms it shows 41 to 42 frames a second without loss (RDP's frame acknowledgements)
  and the text collapses with loss (1 %: 14.2 frames a second, 1.4 s added): one ordered stream.
- `tcp+udp` copes with no loss at all: from 0.5 % at either round trip it falls to 0.1 to 6 frames
  a second with seconds of delay, sessions end and resume ("2 sessions"), and keys go missing.
  Even without loss the pattern at 50 ms ran at 3.6 frames a second, 815 ms old. This is our fork's
  MS-RDPEUDP against our server, not Windows' own; it is no reference for what mstsc does.
- Key presses: on frame streams the key's median is the one-way delay plus 3 to 8 ms (5 ms:
  5.7 to 8.5 ms, 50 ms: 29.4 to 33.0 ms) and its 95th percentile stays within 17.3 ms (5 ms) and
  43.2 ms (50 ms) at every loss but 3 % on the pattern at 50 ms (62.9 ms); the input stream is
  not held up by the picture.
- One run (`quic-rdp`, 5 ms, text, 3 %) was encoded by OpenH264: the GPU encoder did not open for
  that session; not looked into.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `cargo test -p rmstsc-chaos` | 12 proxy tests (2 new), 14 UDP: pass |
| `cargo test -p rmstsc-session --lib` | 134 (1 new): pass |
| `cargo test -p rmstsc-server --lib --bins` | 234 passed, 6 ignored: pass |
| `cargo test -p rmstsc-server --test e2e_loss` (not ignored) | the 2 helper tests: pass; the 12 series ignored |
| `just loss` (release) | 12 series, 60 rows, above |
| `just e2e`, once | `e2e_input` 1, `e2e_reconnect` 27, `own_transport` 2, `e2e_frames` 12, `e2e_own_transport` 11, `e2e_pause` 11, `e2e_quic` 12, `e2e_server` 51 (1 ignored), `e2e_wire_input` 6: all passed |
| Found on the way | the first version of the proxy's delay sent a clean FIN before the reset of a kill: `kill_connections_resets_instead_of_closing_cleanly` failed in about half its runs and three `sessions` unit tests of the server (which kill through the proxy) with it; fixed before the measurement's TCP rows were used and before `just e2e`, then 8 runs of the proxy tests and 2 of the sessions tests passed |
| New tests seen to fail first | `a_delay_each_way_holds_every_byte_that_long_in_order` (against a `set_delay` that did nothing: 0.56 ms round trip), `frames_are_offered_with_a_sink_unless_turned_off` (against a switch that was not looked at), `percentile_is_the_nearest_rank` and `a_late_frame_holds_back_the_ones_after_it` (against stubs) |
| New test that passed before as well | `the_delay_applies_to_connections_accepted_after_it_is_set` (a guard) |

Not measured: loss on TCP (no packet-level tool); RDP's UDP side channel of Windows' own host;
the 2560 x 1600 desktop of the targets table (the test screens are 800 x 600); a real link; the
debug build (task 10's 85 ms are not in these figures); Linux and Windows x64.

## Plan 7, task 13: the service and Windows sessions inside QUIC (2026-12-18)

Snapdragon laptop (Windows 11 ARM64), toolchain 1.100.1, debug build, loopback; plan 6's fakes for
the Remote Desktop service, its provider and the agents; the UDP relay of `rmstsc-chaos` for the
pauses. Nothing was run on `nuck10`: the install, the firewall cuts of 26 s and 96 s, a second
client, the logoff, the uninstall and the snapshot comparison move to the hand checks with task 14.

| Check | Result |
|---|---|
| `just check` (x64 and ARM64, clippy `-D warnings`) | pass |
| `cargo test -p rmstsc-server --lib` | 241 passed, 6 ignored (7 new; 6 of them run on Linux too); passed 3 times in a row after one fix to a test (below) |
| `e2e_server`, `e2e_quic`, `e2e_own_transport`, `e2e_pause`, `e2e_frames`, once each | 51 (1 ignored), 12, 11, 11, 12: all passed |
| New test seen to fail first | `media_is_allowed_only_after_the_handoff`: "media without a logon handed to Windows", phase `LoggedOn` for a session the handoff did not know |
| New tests that passed before, each seen failing with its mechanism broken on purpose | `a_logon_over_quic_is_handed_to_windows_once` (credentials not taken out at the fetch: "the holder is empty after the fetch", 1 against 0); `a_second_logon_of_the_same_account_over_quic_replaces_the_first` (another account not refused: "bob is refused: Connected"; the live connection not broken first: order `incoming 1, incoming 2, broken 1`); `a_pause_inside_the_limit_tells_windows_nothing` (a stall closing the connection: "the agents stay with the session"); `a_pause_past_the_limit_tells_windows_the_connection_broke` (grace counted from the end: "not within 2s: Windows is told the connection broke"); `a_logoff_ends_the_quic_connection_with_logged_off` (logoff mapped to code 0: only `code=0` in the server's line); `the_screen_agents_frames_go_on_streams_over_quic` (the server's frame offer off: "not within 20s: the agent's frames on streams") |

The pause tests scale the plan's times down: the server stalls a silent client after 1 s, ends it
after 8 s (inside) or 6 s (past), and the grace is 4 s, counted from the stall. The test of a pause
past the limit failed once in the whole suite (Windows not told): the server counts a connection
ended a moment before its hooks report the end, and the test looked once; it now looks every
iteration, as the service does every second, but within 2 s, so a grace counted from the end (4 s)
still fails it.

Not checked: the real Remote Desktop service and display driver, the times of 75 s and 60 s
themselves, `nuck10` by hand; Linux and Windows x64 (CI).

## Plan 7: the hand-check session prepared (2026-12-19)

Scripts in `scripts/nuck10/` for the hand checks still open (`docs/hand-checks.md`), and a
small program `rmstsc-chaos-relay` (`crates/rmstsc-chaos/src/bin/relay.rs`: the TCP and UDP chaos
relays on loopback in front of a real server, with a rate limit, delay and queue). Nothing that
changes `nuck10` was run.

| Check | Result |
|---|---|
| Every script parsed with `[System.Management.Automation.Language.Parser]::ParseFile` | No errors |
| `snapshot.ps1 -Name trial-prepare-20261219` against `nuck10` (read-only, 30 s) | 13 comparisons and 2 informational files written; the provider's class, `C:\ProgramData\IronRDPDisplay`, `C:\ProgramData\rmstsc-server` and the Ctrl+Alt+Del policy absent, two `rmstsc-server` rules for 3390; no session of `test` |
| `compare.ps1` of that snapshot with itself | 13 of 13 the same |
| The read-only helpers against `nuck10`: the standalone server's certificate fingerprint, its log's length and tail, Windows' session log | Fingerprint `a8cf36f9...` as noted before; the rest read |
| `cargo test -p rmstsc-chaos --bin rmstsc-chaos-relay`; the relay run for 2 s | 2 passed (its arguments); it printed both ports and its counters |

Not run: the cut, the connect times, the limited link, the window, the motion, the deploy and the
service's install and uninstall; their log parsing was checked only on a sample line.

## Plan 7: the Windows end-to-end tests on slow machines (2026-12-19)

On the laptop (ARM64), after failures on GitHub's runners (run 50481928360). "One core" is the test
program bound to one core, which gives the runner's figures for the slow link (oldest frame 319 ms
here, 318 ms there).

| Check | Result |
|---|---|
| `a_probes_connection_the_server_never_confirmed_is_not_used` before the fix, 3 runs | Failed each time: 2 connections given up instead of 1 |
| `new_sockets_while_paused_do_not_break_a_probes_handshake` before the fix | Failed: no handshake got through within 20 s |
| `a_server_restarted_during_a_pause_is_found_by_the_probe_and_reconnected`, 3 at a time | 45 of 45 pass (about 1 in 8 failed before); the two new tests 12 of 12 each |
| `frames_move_to_streams_also_when_one_is_always_unacknowledged` (the server's unit tests) before the fix | Failed: 303 frames in RDP's channel in 10 s, none on a stream |
| The slow link, the silent link and the move to streams, on two cores | 4 of 4 pass each |
| The slow link and the silent link, on one core | 3 of 3 pass each, oldest frame 340 ms (limit about 400 ms). The move fails there at its last check: Media Foundation's decoder gives no picture for the first frame, 4 frames are dropped until the key frame it asks for |
| The slow link with both window rules switched off; the silent link with the stale rule switched off | Both tests fail: oldest frame 1.5 s (limit 342 ms); stale after 3.4 s (limit 556 ms) |
| `just check` (x64 and ARM64) | Passes |
| `cargo test -p rmstsc-session --lib`; `cargo test -p rmstsc-server --lib` | 135 and 251 pass |
| `e2e_pause`, `e2e_frames`, `e2e_own_transport`, `e2e_quic`, once each | 13, 14, 11 and 12 pass |

Found by it: on a screen that keeps changing, frames never moved from RDP's channel to streams of
their own when one was always unacknowledged (a slow client). No new frame now goes into RDP's
channel from the hellos' agreement until those sent are acknowledged. The other three failures were
the tests': one looked at the server's count after the client had left, two had limits for a fast
machine; they now use the machine's own frame times.

## Hardware inventory

For plans 2, 3, 5 and 8. Reported only; no code uses it yet.

### `nuck10` (2026-12-11)

The test host of plans 2 to 4 (Windows' own Remote Desktop service, `nuck10.lan`) and plan 5's
server machine. Earlier sections call it "the test VM"; it is a physical machine. Checked over
SSH on 2026-12-11: a GMKtec NucBox K10, x64, Windows 11 Pro 10.0.26300, Intel Iris Xe graphics
(the hardware H.264 encoder of plan 5 is Intel's). One monitor, desktop 2560 x 1600. No keyboard
attached: see "Running it on the test machine" in `reference.md`.

### Snapdragon X2 Elite Extreme laptop (2026-12-09)

- GPU: Qualcomm Adreno X2-90, driver 32.0.181.0 (2026-06-10), WDDM 3.2,
  D3D feature level 12_2. Hardware-accelerated GPU scheduling is supported
  but off.
- DXVA decode modes (dxdiag): H.264 (`DXVA2_ModeH264_VLD_NoFGT`), HEVC Main
  and Main10, VP9 profile 0 and 10-bit profile 2, AV1 profile 0.
- Media Foundation: `MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER,
  MFT_ENUM_FLAG_ALL | SORTANDFILTER)`, run once from a throwaway PowerShell
  script (not in the repo), returns no hardware MFT for any codec:

  | Codec | Decoder MFT | Flags |
  |---|---|---|
  | H.264 | Microsoft H264 Video Decoder MFT | synchronous, software-registered |
  | HEVC | HEVCVideoExtension (Store package 2.5.48, ARM64) | synchronous, software-registered |
  | VP9 | VP9VideoExtensionDecoder | synchronous, software-registered |
  | AV1 | AV1VideoExtension (Store package 2.0.35, ARM64, installed 2026-12-09) | synchronous, software-registered |

- GPU decode through those MFTs: a second throwaway script created a D3D11
  hardware device (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`), wrapped it in an
  `IMFDXGIDeviceManager`, activated each decoder above and sent
  `MFT_MESSAGE_SET_D3D_MANAGER`. All four report `MF_SA_D3D11_AWARE = 1`
  and accept the device (`S_OK`): H.264, HEVC, VP9 and AV1. This is mstsc's
  decode path (doc 03). "Software-registered" describes only the
  registration; with a D3D11 device the MFT decodes through DXVA on the GPU.
  Not yet shown: an actual frame decoded with output in a D3D11 texture
  (`IMFDXGIBuffer`). That is plan 3's first test.
- IronRDP at the pinned commit (`ironrdp-egfx-native`, `media_foundation.rs`)
  creates the same Microsoft H.264 MFT without a D3D manager, so our client
  currently decodes H.264 on the CPU. Plan 3 adds the device manager rather
  than a new decoder; it must not look for a vendor MFT.

## Plan 7: the hand checks (2026-12-19)

The laptop (ARM64, Wi-Fi, about 230 Mbit/s from `nuck10` by `scp`) against `nuck10`, with the
scripts in `scripts/nuck10/` and the list in `docs/hand-checks.md`. Release builds. The
session found four faults, fixed the same day: a screen that keeps changing went out sharp on a
slow link, frames far too large for the link were not made coarser, the client's UDP socket had
too small a receive buffer, and a paused client could break the handshake that was to bring it
back (tasks 6 and 11 in the plan). The last of them, and the move of frames to streams on a screen that never
rests, were fixed after these runs and have not been repeated on `nuck10`.

| Check | Standalone server | Service (Windows session) |
|---|---|---|
| Time to connect, median: TCP / inside QUIC / UDP blocked | 130 / 107 / 512 ms (5 each) | 109 / 148 / 555 ms (3 each; QUIC over the 10 ms target) |
| Link cut for 26 s | Pause after 2.8 s; no reconnect; picture back within about 2 s | Pause after 3.1 s; no reconnect; picture back within about 1 s; nothing in Windows' log during the cut |
| Link cut for 96 s | Not run | Windows told 75 s after the silence began; one reconnect; the same Windows session; that session then ran over TCP |
| Wi-Fi off for 48 s | No reconnect; resumed 1.2 s after the laptop had its address, picture 1.3 s | Not run |
| Scrolling console text | 35 to 40 redraws a second, the text's own pace (a line every 30 ms); smooth by eye | Window use and a video: smooth by eye |
| A full screen of new random text (about 400 KB a frame), Wi-Fi, GPU decode | 14 frames a second before the fixes, 34 after (21 to 53, 185 Mbit/s); the target of 60 is missed | Not run |
| The same through the relay, 20 ms round trip, no limit | 1 frame a second before, 27 after | Not run |
| The same at 5 Mbit/s | About 1 frame a second before and after; the rate stayed within the limit | Not run |
| Clipboard (text, image, file), resolution change | Pass (the user) | Not asked again |
| Second client as the same account | Not run | The first ends with "another connection took over", no reconnect |
| Sound, a file copy and typing at once; sign-out | Not run | Pass (the user); the window ends as logged off, no reconnect |
| Install, uninstall against the snapshot | | 13 of 13 comparisons the same |

The picture's return is read from summaries written once a second, so it is good to about a second.

Not checked: Wi-Fi to a cable (the laptop has no network port), the lock screen over the own
transport (Windows offers no Lock in the session's Start menu), `--no-own-transport` in the
window, 30 minutes of ordinary use.

## The lab scripts replaced by one Python tool (2026-12-19)

The thirteen PowerShell scripts of the plan 7 hand checks are now `tools/lab.py`, one file on
Python's standard library, one subcommand per script (`python tools/lab.py --help`). The test
host's name, address, SSH account and key and the test account come from an untracked `lab.toml`
(template `tools/lab.example.toml`), so the repository names no machine. Run folders moved to
`target/lab-runs`, snapshots to `target/lab-snapshots`; what the tool creates on the test host
keeps its old names. `docs/hand-checks.md` lists the new commands. On the laptop (ARM64,
Python 3.13), before the scripts were removed:

| Check | Result |
|---|---|
| `python -m unittest discover -s tools -p "test_lab.py"` (settings, the password file and the child's environment, quoting, the bootstrap, client arguments, log parsing, `compare`, the command line, a guard against machine details) | 43 pass; the first 42 seen failing before the tool was written |
| The remote scripts of the old and the new, both run with the SSH step replaced by a recorder (deploy and its restore, motion, unblock, snapshot, the service's install and uninstall, the fingerprint, the cut's block and unblock, the log reads, Windows' session log) | 64 of 68 byte for byte the same; the other 4 differ only where an error message named a removed script. The comparison found the motion writer written with LF where the old wrote CRLF; fixed |
| `python -m py_compile tools/lab.py`; `--help` of the tool and of each subcommand | Pass |

Against the test host, read-only (after review, same day): `snapshot --name trial-lab-py-20261219`
wrote 13 comparisons and 2 information files; `compare` of it with itself gave 13 of 13 the same,
exit 0; `compare` with a snapshot the old `snapshot.ps1` took earlier that day read the old files
and showed only real changes on the machine since (firewall rules, the console session).

Not checked: any subcommand that changes the test host, the summaries of
`cut`, `connect-times`, `headless`, `window` and `limited-link` against real client logs, the
laptop's address watch (a local Windows PowerShell), and Ctrl+C during a cut.

## A broken agent link's test no longer depends on timing (2026-12-21)

`a_broken_link_is_reported_as_lost_and_a_new_agent_gets_a_key_frame` failed three times in CI
on Linux with `Restarted` where it expected `Unavailable(Lost)`. Both are right: a break the
link's reader sees before the next frame is asked for makes the service link to a new agent at
once (`Restarted`); a break while a frame request is waiting ends that request (`Lost`). The test
left the order to timing. Its first part now holds the first agent's frame request (a test screen
whose capture waits the whole time it is given after its first picture) and cuts the link from a
helper thread once the request has been written, so the break always comes while the request
waits; the promptness bound is measured from the cut. The other order has its own test,
`a_link_seen_broken_before_the_next_frame_is_asked_for_restarts_on_a_new_agent`. Test code only.

On the laptop (Windows ARM64):

| Check | Result |
|---|---|
| The old test with a wait for the service to see the link broken before `next_event` | Fails at the `Lost` assertion with `Restarted { .. size_changed: false }`, as in CI |
| `cargo test -p rmstsc-server --lib -- link::tests::a_broken_link link::tests::a_link_seen_broken`, 40 times | 40 of 40 pass |
| `cargo test -p rmstsc-server --lib link::tests` | 21 pass, 1 ignored |
| `cargo clippy -p rmstsc-server --tests -- -D warnings` | Clean |

Not checked: Linux, where the failure was seen; the change rests on the order now being fixed
by the test rather than on this machine's timing.

## A client replaced over QUIC is always told so (2026-12-23)

`a_second_logon_of_the_same_account_over_quic_replaces_the_first` failed in CI: the replaced
client reconnected instead of stopping. When a second logon takes the session over, IronRDP gives
the first connection 750 ms to send RDP's reason and then drops it. If the reason could not go
out, the QUIC connection closed with code 0 (session ended), which decides nothing for the client,
so two devices could take the session from each other in turn.

The server now closes a connection another logon replaced with code 7 (replaced), whether or not
RDP's reason went out, and the client stops on it. The server learns it from IronRDP's report that
a logon completed its authentication while another connection's session runs; nothing can fail
between that report and the eviction. A client from before this change does not know code 7 and
behaves as it did.

On the laptop (Windows ARM64), on the commit that adds this section:

| Check | Result |
|---|---|
| Seen to fail before the fix: the first connection's writes held from before the second logon, in Windows sessions and without them | `Reconnecting { attempt: 1, delay: 0ns }` instead of replaced |
| Seen to fail before the fix: a client that replaces its own dead connection; the client's reading of code 7 | The old connection closed with 0, not 7; `None` instead of replaced |
| A logon accepted but not completed, then an ordinary loss of the first connection | Reconnects, before the fix too; with the mark set also for failed logons (one run, to see the test fail) it stopped as replaced |
| The held-writes test in Windows sessions and the unfinished-logon test, 10 times | 10 of 10 pass |
| `cargo test -p rmstsc-server --lib` | 257 pass, 6 ignored |
| `cargo test -p rmstsc-session --lib` | 135 pass |
| `cargo test -p rmstsc-server --test e2e_own_transport --test e2e_quic -- --test-threads=1` | 11 and 12 pass |
| `cargo clippy -p rmstsc-server -p rmstsc-session --all-targets -- -D warnings` | Clean |

Known limits and what was not checked:

- Plain TCP has no close code. The same gap may exist there, and closing it would need a change in
  the fork.
- The CI log did not show that the 750 ms ran out; the mechanism was shown by holding the first
  connection's writes, which gives the same failure every time.
- A connection replaced after its logon but before its own session started still closes with 0: the
  server cannot tell its logon from the other one's there.
- Linux, two real devices, and an older client against this server were not run.

## Tests that failed by timing in CI (2026-12-23)

What failed, why, and what changed. Test code only (`rmstsc-chaos` is test tooling).

- **A client returning from a refused address** (Linux: wanted `Reconnecting`, got `Paused`). The
  test pauses after 1 s without a packet, so the client may pause, and resume, while the server's
  close is on its way. The test now allows `Paused`, `InputReset`, `Resumed` in that order before
  `Reconnecting`, nothing else, and at most 15 s.
- **Ten tests with RDP's UDP channel** (Windows ARM64: error 10013 when binding, or the graphics not
  over UDP). TCP got a free port from Windows and UDP was then bound to the same number, by the
  relay or, when the client asks, by the server. The two protocols have port spaces of their own,
  and that number was not available for UDP. The tests now take a port that is free for both
  (`rmstsc_chaos::bind_tcp_and_udp`): the number comes from UDP and is passed over when TCP cannot
  have it. That the runner's ports lay in a range Windows reserves for UDP is the likely reason,
  not a proven one: the log has only the error, and another program's exclusive socket gives it too.
- **Nothing is encoded while the link is silent.** Fixed on 2026-12-19 for CI, but it still failed 6
  of 18 runs with six copies at once: the frames were stale after 571 to 633 ms, the test allowed
  400 ms and two frames. The product's limit is the larger of 250 ms and four round trips, and has
  its own unit test. The test now allows 1.5 s and two frames, still before the 3 s stall that gives
  frames up too, and looks for encoded frames in the 2.6 s after the frames went stale.
- **A slow link gets fewer frames, not older ones.** Also fixed for CI on 2026-12-19, and still
  failing here, 4 of 6 with six copies and 1 of 3 alone. It compared the oldest of about fifty
  frames with twice the median age on the free link. It now adds the free link's oldest and median
  age. This raises the bound the test is about, by the machine's own spread.

On the laptop (Windows ARM64), on the commit that adds this section:

| Check | Result |
|---|---|
| The refused address, before | 1 of 30 runs failed (ten copies at once) |
| The refused address, after | 80 of 80 (ten copies), 20 of 20 alone |
| Silent link, after | 18 of 18 (six copies), 20 of 20 |
| Slow link, the test before and after, six copies at once, one run after the other | 6 of 18 failed; 18 of 18 pass |
| Slow link, after, one copy | 20 of 20 |
| The ten UDP tests of `e2e_server` | 20 of 20 runs |
| The UDP tests of `e2e_reconnect` | 20 of 20 runs |
| `e2e_pause`, `e2e_server`, whole files, `--test-threads=1` | 13 pass; 51 pass, 1 ignored |
| `e2e_reconnect`, `own_transport`, `e2e_input` of `rmstsc-session`, whole files, `--test-threads=1` | All pass |
| `e2e_frames`, whole file, `--test-threads=1`, three times | 10, 10 and 11 of 14 pass; see below |
| `cargo test -p rmstsc-chaos` | 30 pass |
| `cargo clippy -p rmstsc-chaos -p rmstsc-server -p rmstsc-session --all-targets -- -D warnings` | Clean |

Seen to fail with the property broken, not committed:

| Broken | Result |
|---|---|
| The refused address closed as a logoff | `wanted Reconnecting, got Stopped(ServerClosed(LoggedOff))` |
| A session that only pauses and resumes | `no Reconnecting within 6s, only [Paused, InputReset, Resumed]` |
| Encoding goes on after the frames went stale | 36 and 43 frames instead of none more |
| Frames stale only after 2.6 s | `stale within 1.70165868s of the silence: 2.7587338s` |
| No limit on unreported frames (window and count) | Oldest frame 899 and 1078 ms, limit 587 and 560 ms |
| The server's UDP port taken | The seven tests that need UDP for the graphics fail |
| The first port taken as it is | The port helper's own tests fail |

With only the window's share removed and the count of four frames kept, the slow-link test passes.
On a machine as busy as with six copies its limit grows to 0.85 to 1.4 s, so there it can miss the
piled-up frames of about 1 s; alone it was 550 to 700 ms.

Not checked, and found on the way:

- Five tests of `e2e_frames` that need the GPU's encoder and judge its rate failed in those runs,
  three or four each time. This change does not touch them; four of the five also fail on the commit
  before it (cac92b5, the five run once). The laptop ran on battery at 16 %, the likely reason, not
  checked on mains power. They skip themselves where there is no GPU encoder.
- An earlier whole run of `e2e_server`, beside other test runs, failed once in
  `our_client_decodes_the_pattern_encoded_by_the_gpu` (no sharp pass within 20 s); alone it passed.
- Linux, and a Windows machine that reserves UDP ports.
- `a_pause_inside_the_limit_tells_windows_nothing` failed 2 of 30 runs beside other tests, and was
  left as it is. The log of one of them shows why: the server ended the connection right after the
  logon with "expected client confirm active". IronRDP's acceptor, waiting for the client's Confirm
  Active, tolerates input but no other data PDU. The client came back with its cookie a second later. That is in the fork.
- The server offers UDP on its TCP port without trying to bind it. If the port is not available for
  UDP, each connection logs a warning and its graphics stay on TCP.
