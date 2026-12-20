# IronRDP and our fork

The workspace owns application policy, UI, platform integration and release
packaging. Protocol hooks and reusable native codec changes belong in the
[fork](https://github.com/koderi-dp/Iron-rdp). [Cargo.toml](../Cargo.toml)
and [Cargo.lock](../Cargo.lock) define the actual revision.

## The fork

IronRDP comes from `koderi-dp/Iron-rdp`, branch `rmstsc/tcp-stream-hook`, pinned by commit in
the workspace `Cargo.toml` (see "Changing the pin" below). The branch is upstream
`5f0c63d7db4e93ec759afaef003a968358e7eec2` plus the commits below, oldest first. Each is meant
to be small enough to propose upstream; none has been proposed yet (that needs the user's yes).

Local clone: `C:\source\projects\Iron-rdp`. List the commits with
`git log --oneline --reverse 5f0c63d7..rmstsc/tcp-stream-hook`.

The Plan 7 pin is `41c10bfbea4a9cbaa1a6ef1319a2861177977dd1`. Never depend on a moving branch.
Proposing changes upstream requires separate authorization.

## Changing the pin

Review the upstream diff and fork-specific hooks. Test changes in the fork,
then update all related workspace revisions together. Inspect the lockfile,
run the [verification matrix](testing.md) and rebuild matching provider and
driver assets if affected. Roll back the manifest, lockfile and deployment
artifacts together. Keep upstream proposals separate from this repository.

## What the fork adds

### Client

| Commit | What it adds |
|---|---|
| `4ca65a40`, `a552b067` | A hook for the freshly connected TCP stream (socket options, statistics) |
| `8802edec` | The Set Error Info code kept in the disconnect reason |
| `1305c1f3` | The embedder chooses the graphics capability sets |
| `79d588b4` | The embedder supplies the graphics pipeline handler |
| `7f17f9de`, `015d3fe6` | The UDP transport set up alongside the connection |
| `a1deb0e1` | The UDP side channel's state reported to the embedder |
| `95b6a8e0` | The UDP tunnel's round trip handed to the embedder |
| `8aa1fd0b` | A session over a stream the embedder supplies (plan 7) |

### Graphics (egfx, egfx-native)

| Commit | What it adds |
|---|---|
| `e00a841d` | A debug line per graphics frame with codecs, decode and composition time |
| `2e8b9e82` | H.264 decode on the GPU through DXVA, on a D3D11 device |
| `f0d3e479` | External composition: the handler composes the surfaces |
| `aa5fc68b` | GPU-decoded pictures kept on the GPU in shared textures |
| `22bd8d7f`, `658bf387` | A Media Foundation H.264 encoder that takes Direct3D 11 textures |

### UDP transport (rdpeudp, rdpeudp-tokio)

| Commit | What it adds |
|---|---|
| `09d7cf6e`, `48e4c07f` | The connection's round trip, readable by the embedder |
| `1b66ed4d` | The transport's traffic and retransmits, readable by the embedder |

### Server

| Commit | What it adds |
|---|---|
| `c6ba4966` | The bitmap scan width in bytes, which mstsc requires |
| `a0b7fe23` | Auto-detect sent only to a client that supports it |
| `f280524b` | The bandwidth measured around a single write |
| `c3ce5810` | `ConnectionInfo::tag`: the tag of the connection that logged on (plan 7) |
| `41c10bfb` | `IncomingConnection::without_udp`: no UDP side channel offered on a connection the embedder marks (plan 7) |

### Clipboard (cliprdr, cliprdr-native)

| Commit | What it adds |
|---|---|
| `c682814d` | Clipboards created on several threads at once |
| `b75e996c`, `4af131df` | No remote or local file names in the log lines |

### Session protocol provider (`server/termsrv`, wtsprotocol)

Runs inside Windows' Remote Desktop service (plan 6); `unsafe` is allowed there under our rule.

| Commit | What it adds |
|---|---|
| `fe3fbc4a` | No panic across COM (a panic becomes `E_UNEXPECTED`) |
| `b19a48f9`, `a2f1690a` | A connection's credentials fetched once, each client waited for on its own |
| `7ac73fa8` | Credentials wiped and kept out of debug output |
| `e9140d2c` | Only a control pipe created with administrative rights is asked |
| `cc883eb3` | No user names in the debug log |
| `58d5f6ef` | A protocol version in every control-pipe message |
| `fe366f9a` | Windows' remote audio component named, so the session has a sound device |

### Display driver (idd)

| Commit | What it adds |
|---|---|
| `554819bd` | The size and field offsets of every hand-written structure asserted against the headers |
| `f6cf8b78` | No call to an IddCx function the framework does not provide |
| `f9beb2ad` | The debug log off unless asked for, and capped |
| `bed33316` | No panic unwinds out of a driver callback |
| `1849c7f6` | An ARM64 driver package |

## Historical source review

These observations describe the original upstream base. Check current code
before treating a limitation as outstanding.

Written 2026-12-09, after reading IronRDP's source at commit
`5f0c63d7db4e93ec759afaef003a968358e7eec2` (master, 2026-12-09).

### Correction to the earlier survey

The first survey of Rust crates (since removed) was written from IronRDP's README. The
source tree shows far more already exists, so several "gaps" it listed were wrong:

| Earlier claim | What the source shows |
|---|---|
| H.264 / AVC444 graphics pipeline missing | `ironrdp-egfx` (16k lines) implements it; `ironrdp-egfx-native` decodes H.264 with Media Foundation; OpenH264 optional |
| RemoteApp missing | `ironrdp-rail`, `ironrdp-gfxredir` |
| UDP is reliable version 2 only on the client | Still true for the client engine, but `ironrdp-rdpeudp` implements both MS-RDPEUDP and MS-RDPEUDP2 |
| Client is a small viewer | `ironrdp-client` is a 22k-line embeddable engine: auto-reconnect, UDP, drives, printers, smart card, audio, camera, clipboard, gateway, Azure Virtual Desktop |
| Server is a skeleton | `ironrdp-server` (15k lines) plus an experimental Windows TermService protocol provider, session helper and indirect display driver under `server/termsrv` |

So we do **not** need to build an RDP client or server from parts. We build
on IronRDP's engine and spend our effort where it is weak.

### Where IronRDP is weak (verified in source)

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

### Platforms (decided 2026-12-09)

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
