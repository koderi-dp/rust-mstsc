# Roadmap

Written 2026-12-09, after reading IronRDP's source at commit
`5f0c63d7db4e93ec759afaef003a968358e7eec2` (master, 2026-12-09).

## Correction to the earlier survey

`research/rust-building-blocks-survey.md` was written from IronRDP's README. The
source tree shows far more already exists, so several "gaps" in that document
are wrong:

| Earlier claim | What the source shows |
|---|---|
| H.264 / AVC444 graphics pipeline missing | `ironrdp-egfx` (16k lines) implements it; `ironrdp-egfx-native` decodes H.264 with Media Foundation; OpenH264 optional |
| RemoteApp missing | `ironrdp-rail`, `ironrdp-gfxredir` |
| UDP is reliable version 2 only on the client | Still true for the client engine, but `ironrdp-rdpeudp` implements both MS-RDPEUDP and MS-RDPEUDP2 |
| Client is a small viewer | `ironrdp-client` is a 22k-line embeddable engine: auto-reconnect, UDP, drives, printers, smart card, audio, camera, clipboard, gateway, Azure Virtual Desktop |
| Server is a skeleton | `ironrdp-server` (15k lines) plus an experimental Windows TermService protocol provider, session helper and indirect display driver under `server/termsrv` |

So we do **not** need to build an RDP client or server from parts. We build
on IronRDP's engine and spend our effort where it is weak.

## Where IronRDP is weak (verified in source)

1. **Reconnect policy is minimal.** `AutoReconnectPolicy` retries only while
   an auto-reconnect cookie exists, with a fixed 1 second delay and a fixed
   attempt count. No backoff, no jitter, no reconnect with credentials when
   the cookie is gone, no outage time budget, no distinction between a wrong
   password and a dropped link at the embedder level.
2. **No GPU path.** Both `ironrdp-client` and `ironrdp-viewer` describe
   themselves as "without GPU acceleration". Frames reach the embedder as
   CPU pixel buffers (`Vec<u32>`), and the viewer presents with `softbuffer`.
   The `H264Decoder` trait returns CPU bitmaps or planes.
3. **Disconnect codes are not exposed.** The embedder sees
   `disconnect_reason: 0` and a text description, not the server's error
   code.
4. **Server encoding is CPU bitmap/RemoteFX by default**; AVC420 can be sent
   by the display handler but capture and hardware encode are the
   embedder's job. The Windows TermService provider is marked experimental.

## Platforms (decided 2026-12-09)

The client is portable: Windows (x64 and ARM64), Linux and macOS. Windows
comes first and is verified by hand. Linux is built and tested locally (in
WSL) and in CI from plan 2 on, and gets its features after the Windows work.
macOS comes later, built and tested only on GitHub Actions macOS runners,
since there is no Mac for development. The server (plans 5 and 6) is Windows-only: since 2026-12-12
its core names no OS types and reaches capture, input, the account check, display power, the
encoder, clipboard and sound through interfaces, but only the Windows implementations exist.
Consequences for the client:

- Window and input: `winit`. Rendering: `wgpu` (DirectX 12 on Windows, Vulkan
  on Linux, Metal on macOS) with WGSL shaders. Connection dialog and settings:
  `egui` on the same renderer. Clipboard through IronRDP's native backends (`WinClipboard` on Windows), audio through IronRDP's `cpal` playback.
- Raw Direct3D 11 presentation was considered and rejected: it would suit a
  Windows-only client, but not a portable one.
- Hardware decode is per platform behind one decoder interface: Media
  Foundation with a D3D11 device on Windows (frames shared into DirectX 12),
  VA-API or Vulkan Video on Linux, VideoToolbox on macOS. Software decode
  (Media Foundation without a device, or OpenH264) uploaded to a wgpu texture
  is the fallback everywhere.
- Platform code that needs `unsafe` (decode, texture sharing, system-key
  capture) lives in one platform crate with one module per OS.

## Plans

Each plan produces working, testable software on its own.

| # | Plan | Result | Depends on |
|---|---|---|---|
| 1 | **Resilient client core** (`docs/plans/01-resilient-client-core.md`) | Headless client that survives link drops with backoff, credential fallback and correct stop rules; fault-injection tests; builds for x64 and ARM64 | none |
| 2 | Windowed client (`docs/plans/02-windowed-client.md`) | Daily-usable on Windows x64 and ARM64: `winit` window, keyboard (scancodes) and mouse, clipboard, audio, system keys in fullscreen; software-decoded frames uploaded to a `wgpu` texture; scaling in a shader; `egui` connection dialog with optional Windows Credential Manager. CI on GitHub Actions builds and tests Windows and Linux; Linux features follow after Windows | 1 |
| 3 | Zero-copy hardware decode | Per platform, Windows first: Media Foundation decodes to D3D11 textures shared into wgpu's DirectX 12 device, presented without CPU readback; NV12, AVC444 and deblock shaders from doc 03 in WGSL. On Windows the decoder is the same Microsoft H.264 MFT IronRDP already uses, given a D3D11 device manager (verified on Snapdragon, see `verification.md`). Then Linux (VA-API or Vulkan Video), then macOS (VideoToolbox). Platform code in the one crate allowed `unsafe`. Needs an extension to IronRDP's `H264Decoder` trait, and a way for the embedder to see which codec each update uses, both proposed upstream | 2 |
| 4 | Transport resilience II | Heartbeat-driven drop detection, short per-phase connect timeouts, network-change detection, UDP enabled and measured, server error codes exposed (upstream change) | 1 |
| 5 | Standalone server | `ironrdp-server` with Windows screen capture, Media Foundation H.264 encode over the graphics pipeline, input injection, clipboard, audio | 1 for test client |
| 6 | Server on real Windows sessions | Evaluate and harden IronRDP's TermService provider and display driver | 5 |
| 7 | Own transport between our client and our server (`docs/plans/07-own-transport.md`) | The RDP session inside one QUIC connection, input and picture on streams of their own, quality that follows the connection, a pause instead of a reconnect when the link drops or the network changes, TCP where UDP is blocked. Off by default (`--own-transport`). Postponed: datagrams with repair data; not planned: AV1 | 4, 5 |
| 8 | Benchmarks against mstsc and Moonlight | Reconnect time, input-to-photon latency, frame rate, CPU and GPU load on NVIDIA, Intel and Snapdragon; mstsc as the RDP baseline, Moonlight (with a Sunshine host) as the low-latency streaming baseline | 2, 3 (7 for the transport comparison) |
| 9 | Server on GNOME (`docs/plans/09-gnome-server.md`, draft) | `rmstsc-server` on Linux with GNOME 50 or later: a logon joins the user's existing session or starts one on the machine's seat, at the client's resolution and scale, with the machine's monitors off; locked on disconnect. Mutter screen cast over PipeWire, libei input, VA-API encode | 5, 6; started after 7 |
| — | Follow-up: the client's display scale in Windows sessions (noted 2026-12-19) | Our client sends its desktop scale, but the server does not pass it to Windows (`ClientData` in `sessions/handoff.rs` has no scale) and the fork's display driver reports a fixed 100 % (`MonitorScaleFactor` in `server/termsrv/crates/ironrdp-idd/src/remote.rs`), so a Windows session runs at 100 % unless the account sets its own. Pass the scale through the handoff to the driver (a small fork change). Plan 5's shared-screen server keeps ignoring it by design: the client scales the picture | 6; after plan 7 is merged |

Where each plan stands: `docs/status.md`.

Plan 1 is first because resilience is the stated priority, it needs no GPU
work, and its fault-injection harness is reused by every later plan.

## Own transport

Decided and built in plan 7: `docs/plans/07-own-transport.md` (why QUIC, what was weighed, the
measurements). Later, not planned: peer-to-peer connections through NAT (ICE with STUN, a relay as
fallback).

## Open risks

- IronRDP is pinned by git commit; most of the crates we use are version
  0.x and their APIs change. Each upgrade is a deliberate task.
- Since 2026-12-10 the workspace builds IronRDP from our fork
  (`koderi-dp/Iron-rdp`, pinned by commit), which carries the changes plan 4
  needs. Every change we do not get accepted upstream has to be carried
  across each upgrade, so each one stays small.
- Plan 3 depends on a trait change in IronRDP, which also goes into the fork.
- Live resize depends on an IronRDP change too. When the server has no Display
  Control channel, IronRDP answers a resize request with a full reconnect at the
  new size, and it does not report whether the channel is up. Against the test
  host (no Display Control; mstsc caps its window at the session size there) this
  dropped the session on every resize and could land on the lock screen. Until
  IronRDP reports Display Control readiness or lets the embedder turn the
  reconnect fallback off, the window scales only (decided 2026-12-10).
- Plan 1 has run and passed on Snapdragon X2 Elite hardware (see
  `verification.md`). The Media Foundation decoders there accept a D3D11
  device; no frame has yet been decoded on the GPU.
- Sharing D3D11 decoder output into wgpu's DirectX 12 device uses wgpu's HAL
  API (`create_texture_from_hal`), which changes between wgpu releases. Pin
  wgpu and treat each upgrade as a task.
- Capturing system keys (Windows key, Alt+Tab) differs per platform: a
  keyboard hook on Windows, an event tap with the Accessibility permission on
  macOS, and separate X11 and Wayland mechanisms on Linux.
- No GPU-accelerated Linux is available yet. Plan 1 builds and passes on
  Linux in WSL (see `verification.md`), but WSLg on the Snapdragon laptop
  renders on the CPU (`llvmpipe`), and GitHub's hosted Linux runners have no
  GPU either. Plan 2 can be tested functionally there; Linux GPU performance
  and VA-API decode (plan 3) need native Linux hardware.
- macOS is tested only in CI, so anything that needs a person at the machine
  (the Accessibility permission for system keys, visual checks) cannot be
  checked until someone runs it on a Mac.
