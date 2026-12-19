# IronRDP integration

The workspace owns application policy, UI, platform integration and release
packaging. Protocol hooks and reusable native codec changes belong in the
[fork](https://github.com/koderi-dp/Iron-rdp). [Cargo.toml](../Cargo.toml)
and [Cargo.lock](../Cargo.lock) define the actual revision.

## Fork baseline

IronRDP comes from our fork `koderi-dp/Iron-rdp`, pinned to commit
  `1849c7f64de27178d2775bd95f134a8c5b7b1d20` (branch `rmstsc/tcp-stream-hook`:
  upstream `5f0c63d7db4e93ec759afaef003a968358e7eec2` plus our changes, since
  2026-12-10: the TCP stream hook, the disconnect code, per-frame timing
  in the graphics client, embedder-chosen graphics capability sets, and
  H.264 decode on a D3D11 device with pictures in shared textures, external composition of the graphics pipeline, and a UDP setup that runs
  alongside the connection, the server's bitmap scan width in bytes, which
  mstsc requires, a Media Foundation H.264 encoder that takes Direct3D 11 textures, auto-detect only for clients that support it, the bandwidth of a single write, the UDP side channel's state and round trip reported to the embedder, clipboards created on several threads at once, no file names in the clipboard's log lines, the UDP transport's traffic and retransmits reported to the embedder, and a hardened session protocol provider: no panic across COM, credentials fetched once and wiped, only a control pipe made with administrative rights is asked, a protocol version in its messages; and it names Windows' remote audio component, so its sessions have a sound device; and a hardened display driver: its structures asserted against the headers, no call to a function the framework lacks, its log off unless asked for and capped, no panic out of a callback, an ARM64 package). Never depend on a branch; moving the pin or the upstream base
  is a deliberate task. A change to IronRDP is made in a clone of the fork,
  tested there, pushed, and then pinned here. Keep each change small enough
  to propose upstream.

## Changing the pin

Review the upstream diff and fork-specific hooks. Test changes in the fork,
then update all related workspace revisions together. Inspect the lockfile,
run the [verification matrix](TESTING.md) and rebuild matching provider and
driver assets if affected. Roll back the manifest, lockfile and deployment
artifacts together. Keep upstream proposals separate from this repository.

## Historical source review

These observations describe the original upstream base. Check current code
before treating a limitation as outstanding.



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
