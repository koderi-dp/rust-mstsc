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
  fatal: no display, not interactive, rotated, unexplained OS errors. Not yet checked on `nuck10`.

## Task 3: H.264 over the graphics pipeline, encoded on the CPU first

The purpose is to get the pipeline glue right with an encoder that already exists.

- [ ] A graphics handler: surface created and mapped when the client is ready, recreated after a
  resize, a full frame on a redraw request.
- [ ] Frames encoded with OpenH264 from captured pixels, sent as AVC420 with the dirty rectangles
  as regions. A client without the pipeline keeps the bitmap path of task 2.
- [ ] Pacing: no frame is encoded while the acknowledgement window is full; the newest screen
  content wins and stale frames are never queued.
- [ ] Sharp text: after motion stops, the still areas are sent again at high quality (the Windows
  host does the same in stages, plan 3 task 5).
- [ ] End-to-end test with our client's decoder: the decoded picture matches the test pattern
  within a tolerance, and a full acknowledgement window stops submissions.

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

## Task 5: Clipboard and sound

- [ ] Clipboard through IronRDP's `WinClipboard` on the server side: text, images and files in
  both directions.
- [ ] Sound: WASAPI loopback capture of the default output device in `rmstsc-platform`, sent over
  the sound channel. Codec decided from what our client and mstsc accept (PCM is the safe start).
- [ ] No sound capture while no client is connected.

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
