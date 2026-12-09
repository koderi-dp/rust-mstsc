# Roadmap

Written 2026-12-09, after reading IronRDP's source at commit
`5f0c63d7db4e93ec759afaef003a968358e7eec2` (master, 2026-12-09).

## Correction to the earlier survey

`02-rust-building-blocks-survey.md` was written from IronRDP's README. The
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

## Plans

Each plan produces working, testable software on its own.

| # | Plan | Result | Depends on |
|---|---|---|---|
| 1 | **Resilient client core** (`docs/superpowers/plans/2026-12-09-resilient-client-core.md`) | Headless client that survives link drops with backoff, credential fallback and correct stop rules; fault-injection tests; builds for x64 and ARM64 | none |
| 2 | Windowed client with GPU presentation | Window, input, clipboard, audio; frames uploaded to a wgpu (DirectX 12) texture; scaling in a shader | 1 |
| 3 | Zero-copy hardware decode | Media Foundation decodes to GPU textures that are presented without CPU readback; NV12, AVC444 and deblock shaders from doc 03. The decoder is the same Microsoft H.264 MFT IronRDP already uses, given a D3D11 device manager (verified on Snapdragon, see `verification.md`). Lives in one dedicated crate, the only one allowed `unsafe`. Needs an extension to IronRDP's `H264Decoder` trait, and a way for the embedder to see which codec each update uses, both proposed upstream | 2 |
| 4 | Transport resilience II | Heartbeat-driven drop detection, short per-phase connect timeouts, network-change detection, UDP enabled and measured, server error codes exposed (upstream change) | 1 |
| 5 | Standalone server | `ironrdp-server` with Windows screen capture, Media Foundation H.264 encode over the graphics pipeline, input injection, clipboard, audio | 1 for test client |
| 6 | Server on real Windows sessions | Evaluate and harden IronRDP's TermService provider and display driver | 5 |
| 7 | Extensions between our client and our server | Move channels back to TCP when UDP fails instead of disconnecting; evaluate AV1 | 4, 5 |
| 8 | Benchmarks against mstsc | Reconnect time, input-to-photon latency, frame rate, CPU and GPU load on NVIDIA, Intel and Snapdragon | 2, 3 |

Plan 1 is first because resilience is the stated priority, it needs no GPU
work, and its fault-injection harness is reused by every later plan.

## Open risks

- IronRDP is pinned by git commit; most of the crates we use are version
  0.x and their APIs change. Each upgrade is a deliberate task.
- Plan 3 depends on a trait change in IronRDP. If upstream declines it we
  carry a fork.
- Plan 1 has run and passed on Snapdragon X2 Elite hardware (see
  `verification.md`). GPU decode behaviour on Snapdragon is still from web research
  and dxdiag only; plan 3 must confirm a hardware Media Foundation decoder.
