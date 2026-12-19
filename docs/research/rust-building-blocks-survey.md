# Open-Source Rust Building Blocks — Client + Server Survey

**Goal:** build an RDP **client** and **server** in Rust, assembled from the best
available open-source components, better than Microsoft's mstsc (more stable,
faster, resilient to disconnects).

**Status:** research/landscape survey. Plan comes next.

**Confidence note.** Crate/project facts below were gathered from web search and
one fetch of the IronRDP README (2026-12-09). Items marked **(verified)** were
confirmed from docs.rs / the project README this session; items marked
**(well-established)** are mature, widely-used crates stated from general
knowledge and should be re-pinned to exact versions at plan time. "NOT in X"
claims mean "not found in the sources read," not proof of absence.

---

## 0. Strategic conclusion (the headline)

**Build on IronRDP (Devolutions). Do not start the protocol from scratch.**

- It's the **only mature Rust RDP stack**, and it already targets **both client
  and server** ("Connect to Windows hosts or expose your own desktop through the
  acceptor and server skeleton"). Every other Rust RDP project found
  (ClawTank, macrdp, hypr-rdp, lamco-rdp, qemu-rdp) is *built on* IronRDP.
  FreeRDP/xrdp are the only serious alternatives and they're C. (verified)
- Its core is **sans-I/O** and `no_std`-compatible: "performs no I/O, so
  applications supply the transport and runtime," and is "continuously fuzzed."
  (verified)
- Licensed **MIT OR Apache-2.0**. (verified)

Why this matters for *our* goals: the sans-I/O design means **we own the
transport, reconnect, and scheduling layer** — which is exactly where mstsc's
stability/resilience lives (see `research/mstsc-reverse-engineering.md` §3–4). We get
a fuzzed, correct protocol core for free and spend our effort on the parts that
actually differentiate: transport resilience, auto-reconnect UX, and the H.264
pipeline.

So the project is really: **IronRDP core + our transport/resilience layer + our
codec pipeline + (server) our capture/encode/input layer + our UX.**

---

## 1. IronRDP: what we get vs. what's missing

### Provided (verified from README)
| Area | Supported |
|---|---|
| Core | Sans-I/O, `no_std`, fuzzed; meta crate `ironrdp` with per-feature standalone crates (`ironrdp-pdu`, `-connector`, `-session`, `-server`, `-viewer`, `-agent`) |
| Client decode | raw bitmap, Interleaved RLE, RDP 6.0 bitmap compression, **RemoteFX (RFX)** |
| Server encode | RDP 6.0 bitmap, RemoteFX, optional NSCodec, optional **QOI / QOI+zstd** |
| Codec primitives (libs) | ClearCodec, **RemoteFX Progressive**, ZGFX, EGFX PDUs |
| Bulk compression | MPPC, NCRUSH, XCRUSH |
| Security | **TLS 1.2/1.3**, **NLA via CredSSP (NTLM + Kerberos)**, KDC proxy, RDCleanPath |
| Channels | SVC + **DVC/DRDYNVC**, **CLIPRDR** (clipboard), **RDPSND** (audio out), **RDPDR** (device + smart card), display control (dynamic resize), echo/RTT, alt input, USB redirection |
| Gateway | MS-TSGU transport, RDCleanPath/KDC proxy |
| Targets | native, **WASM**, .NET (Diplomat FFI), web component |

### Gaps vs mstsc we'd have to build/extend
| Gap | Notes | Effort signal |
|---|---|---|
| **H.264 / AVC420 / AVC444 (EGFX)** | NOT in IronRDP; mstsc's main modern codec. Need to wire EGFX AVC PDUs to an external H.264 codec (below). **This is the single biggest build item.** | High |
| **HEVC / H.265** | Not present; mstsc supports it. Optional. | Med |
| **UDP multitransport** | In progress upstream: `ironrdp-rdpeudp` (state machine), `ironrdp-rdpemt` (tunnel), `ironrdp-rdpeudp-tokio` (driver). Client = **reliable RDP-UDP2 only**; **lossy RDP-UDP-L, FEC, DTLS, legacy v1/v2 data = not implemented**. Server UDP bootstrapping being wired in (PRs #1951/#1954); ICE/STUN/TURN proposed (#2245). | Med–High (co-develop upstream) |
| **RDSTLS** | Not mentioned; needed for AVD / server-redirection scenarios. | Med |
| **RemoteApp / RAIL** | Not mentioned. | Med |
| **Server audio input, full device redir on server** | Server skeleton is minimal; redirection is mostly client-described. | Varies |

> The UDP/lossy/FEC gap overlaps *exactly* with our resilience goal — so this
> isn't just a gap, it's the area where we were going to invest anyway.

---

## 2. Component inventory (best open-source Rust option per layer)

### Security / auth
| Need | Crate | Status |
|---|---|---|
| SSPI / CredSSP / NTLM / Kerberos / Negotiate / PKU2U | **`sspi`** (sspi-rs, Devolutions) v0.21.x | (verified) Pure-Rust SSPs, uses native on Windows; already used *by* IronRDP. Kerberos partially verified. |
| TLS 1.2/1.3 | **`rustls`** | (well-established) Pure Rust; IronRDP already integrates TLS. |
| Crypto primitives | `ring` / `aws-lc-rs`, `rsa`, `sha2` | (well-established) |

### Transport (our differentiation layer)
| Need | Option | Status |
|---|---|---|
| Async runtime | **`tokio`** | (well-established) IronRDP's I/O drivers use it. |
| TCP | tokio `TcpStream` | — |
| Reliable UDP (RDP-UDP2) | **`ironrdp-rdpeudp` + `-rdpemt` + `-rdpeudp-tokio`** | (verified) Reliable UDP2 only today. |
| Lossy UDP + FEC | **build it** (contribute upstream) | Gap. Matches MS-RDPEUDP lossy mode. |
| NAT traversal | ICE/STUN/TURN (IronRDP PR #2245; or `str0m`/`webrtc-rs` ICE) | (verified in-progress) |
| *Design option:* QUIC as a modern transport | **`quinn`** | (well-established) Not RDP-standard, but worth evaluating for a proprietary fast path between our client and our server. |

### Client — rendering & media
| Need | Crate | Status |
|---|---|---|
| H.264 decode (software) | **`openh264`** (BSD, bundles Cisco C) | (verified) H.264 only. |
| H.264 decode (pure Rust) | `rusty_h264` | (verified) Young; decoder bit-exact vs Cisco, Constrained Baseline encoder. Watch maturity. |
| H.264/H.265 decode (hardware) | **Media Foundation / DXVA** via `windows` crate; or `shiguredo_nvcodec` (NVDEC) | (verified) Mirrors how mstsc decodes. |
| GPU present | **`wgpu`** (D3D12/Vulkan/Metal) or raw `windows` D3D11/DXGI | (well-established) |
| CPU framebuffer fallback | `softbuffer` (IronRDP viewer uses software rendering) | (well-established) |
| Window / input events | `winit` | (well-established) |
| Audio playback | **`cpal`** | (well-established) |

### Server — capture, encode, input
| Need | Crate | Status |
|---|---|---|
| Screen capture (Windows) | **`windows-capture`** v2.0.0 (Graphics Capture API + DXGI Desktop Duplication, HW encode) | (verified) Strongest option. |
| Screen capture (alt) | `rusty-duplication` (DXGI DD + shared memory), `dxgi-capture-rs` | (verified) DD-only; check maintenance. |
| H.264 encode (software) | **`openh264`** (encode), `x264` bindings (**GPL — license trap**, avoid or isolate) | (verified openh264); x264 caution. |
| H.264/H.265/AV1 encode (hardware) | **`shiguredo_nvcodec`** (NVENC), or Media Foundation / AMF / QSV via `windows` | (verified) HW H.264/H.265/AV1. |
| Input injection | **`enigo`** (wraps `SendInput`), or raw `SendInput` via `windows` crate | (verified) Mind UIPI/elevation limits; raw SendInput for full control. |
| Audio capture | `cpal` (loopback/WASAPI) | (well-established) |

### "Better than mstsc" codec options (optional, differentiation)
- **AV1**: `rav1e` (encoder, Rust) + `dav1d` via `dav1d-rs` (decoder). Not an RDP
  standard codec, but between *our* client and *our* server we can negotiate a
  superior codec. (well-established)

---

## 3. Licensing map (keep it clean)
- IronRDP, sspi, rustls, tokio, wgpu, winit, cpal, windows, quinn → **MIT/Apache-2.0** (permissive). ✅
- openh264 → **BSD-2** ✅ (Cisco binary royalty nuance for shipping OpenH264 binaries — note for distribution).
- **`x264` → GPL** ⚠️ — avoid for a permissive product, or keep strictly optional/isolated.
- `dav1d` → BSD ✅; `rav1e` → BSD ✅.
- NVIDIA Video Codec SDK (behind `shiguredo_nvcodec`) → NVIDIA SDK license ⚠️ (redistribution terms apply).

---

## 4. Where "better" actually comes from (ranked)
1. **Transport resilience** — own the sans-I/O transport: parallel TCP + reliable
   UDP, health-checked failover, lossy+FEC path (the upstream gap), correct
   teardown. `tokio` + Rust ownership tames the concurrency mstsc gets wrong.
2. **Auto-reconnect UX** — persist ARC cookie, seamless resume without tearing
   down decoder/channel state, backoff+jitter. (Protocol feature; see RE doc §4.)
3. **Lean media path** — fewer copies decode→texture→present; hardware decode via
   MF/DXVA/NVDEC; tight input latency.
4. **Codec edge** — complete the AVC420/444 EGFX pipeline (parity with mstsc) and
   optionally add AV1 for our-client-to-our-server (beyond mstsc).
5. **Correctness & portability** — fuzzed protocol core, property-tested state
   machines, cross-platform (native/WASM) by construction.

---

## 5. Scope reality check (for the plan)
- **Client first, then server** is the natural order: the client is closer to
  done in IronRDP; the server needs capture+encode+input glue we must write.
- A credible **v1 client**: IronRDP connector/session + TLS/NLA (rustls/sspi) +
  RemoteFX/bitmap decode + our transport layer + winit/wgpu present + clipboard +
  audio out. **Add AVC decode** to reach mstsc visual parity.
- A credible **v1 server**: `ironrdp-server` skeleton + windows-capture + H.264
  encode (MF/NVENC) wired to EGFX + enigo/SendInput + clipboard + audio.
- Biggest risks/unknowns to resolve in the plan: (a) EGFX AVC pipeline effort,
  (b) lossy-UDP/FEC co-development with upstream, (c) hardware-decode binding
  surface per GPU vendor, (d) how much of `ironrdp-server` is truly usable vs
  skeleton (needs a code read of the crate, not just the README).

---

## 6. Addendum: better options for GPU decode, encode and render

Follow-up search (2026-12-09) for alternatives to "Media Foundation + raw
D3D11". Everything here is from search results, not from running the code, so
each item needs a short spike on real hardware before we commit.

| Option | What it gives | Risk |
|---|---|---|
| **`gpu-video`** (Software Mansion, part of smelter; formerly `vk-video`) | Hardware decode **and** encode through Vulkan Video, no FFmpeg, frames exposed as wgpu textures (NV12 planes). H.264 decode and encode; H.265 encode, H.265 decode being contributed. Windows and Linux. One crate could serve both client decode and server encode. | Young. Needs Vulkan Video driver support; NVIDIA/AMD/Intel coverage on Windows not confirmed. Requires wgpu's Vulkan backend. Creates its own device today (issue #2191). |
| **wgpu + shared D3D texture import** (`create_texture_from_hal`, or the `wgpu-external-frame` crate) | Keep the Windows-native decoder (Media Foundation / D3D11VA / D3D12) and still render with wgpu, with no pixels through the CPU. | Uses wgpu's lower-level HAL API, which changes between wgpu releases. D3D12 path needs shared NT handles opened on wgpu's device; NV12 import on NVIDIA's Vulkan driver unverified. |
| **RustDesk `hwcodec`** | H.264/H.265 hardware encode and decode across NVENC, AMF and Quick Sync, with a Windows D3D11-texture (zero-copy) path. Proven in a shipping remote-desktop product. | Built on FFmpeg and vendor SDKs (C/C++). Licence of the crate not confirmed; RustDesk itself is AGPL-3.0. Check before use. |
| **FFmpeg hwaccel** (`ffmpeg-next`, `rsmpeg`) | Broadest codec and vendor coverage (D3D11VA, D3D12VA, NVDEC, QSV, AMF). | Large C dependency, LGPL/GPL build options to manage. Not "all Rust". |
| **Media Foundation via `windows` crate** | What mstsc itself uses; works on every Windows GPU. | Windows only; most hand-written code. |

**Recommendation for the plan:** put decode and encode behind our own traits
and make the renderer wgpu. Try `gpu-video` first because it is all-Rust,
covers both client and server, and is cross-platform. Keep Media Foundation
(with shared-texture import into wgpu) as the Windows fallback and `openh264`
as the software fallback. A one-day spike on the target GPUs decides whether
`gpu-video` is the primary or the fallback.

## 7. Decision input: target GPUs are NVIDIA, Intel and Snapdragon (Windows ARM)

Checked 2026-12-09 by web search; nothing was run on hardware.

| Path | NVIDIA | Intel | Snapdragon (Adreno, Windows ARM64) |
|---|---|---|---|
| Vulkan Video (`gpu-video`) | Decode listed in driver notes | Decode works but has open corruption bugs on Windows drivers; encode on Windows not confirmed | Decode queue extension reported missing; **not usable** |
| Media Foundation (D3D11) | Yes | Yes | Yes, and reported as the **only** route to the hardware encoder on Snapdragon X2 |
| Vendor SDK | NVENC/NVDEC | Quick Sync | None |

**Conclusion.** Section 6 recommended trying `gpu-video` first. With Snapdragon
in scope that is reversed: **Media Foundation is the primary decode and encode
path on Windows**, because it is the only one that covers all three vendors.
`gpu-video` becomes an optional backend (useful later for Linux), and
`openh264` stays as the software fallback (it builds for ARM64).

Consequences for the plan:
- Build and test natively for `aarch64-pc-windows-msvc` as well as x86-64
  from the start. Emulated x64 on ARM falls back to software decode.
- Renderer: wgpu on its DX12 backend, importing decoder output as shared D3D
  textures. Do not depend on wgpu's Vulkan backend on Windows.
- Expect vendor quirks behind the Media Foundation interface: asynchronous
  encoder MFTs and rate control differ per vendor, and Snapdragon hardware
  codecs are reported limited to 8-bit 4:2:0. HEVC encode on Snapdragon
  varies by chip and driver.
- 8-bit 4:2:0 only on Snapdragon fits AVC420 and AVC444 (which is two 4:2:0
  streams), so the RDP codecs are not affected.
- IronRDP's Windows build needs NASM; whether its dependencies all build for
  ARM64 Windows is unverified.

Sources: https://github.com/omacom/omarchy/issues/22142 ,
https://github.com/IGCIT/Intel-GPU-Community-Issue-Tracker-IGCIT/issues/1651 ,
https://www.phoronix.com/news/Intel-Vulkan-Video-Disable-New ,
https://developer.nvidia.com/vulkan-driver ,
https://github.com/obsproject/obs-studio/pull/11993 ,
https://github.com/Jcollier0120/ffmpeg-winarm64-lean/pull/2 ,
https://handbrake.fr/docs/en/latest/technical/video-mediafoundation.html

## Sources
- gpu-video: https://lib.rs/crates/gpu-video , https://github.com/software-mansion/smelter (issues #2191, #2370)
- wgpu external textures: https://github.com/gfx-rs/wgpu/pull/6161 , https://github.com/water-rs/wgpu-external-frame , https://github.com/gfx-rs/wgpu-native/issues/621
- hwcodec: https://github.com/rustdesk-org/hwcodec , https://docs.rs/hwcodec
- IronRDP: https://github.com/Devolutions/IronRDP , https://docs.rs/ironrdp-server
- IronRDP UDP multitransport: issue #140, PRs #1951 #1954 #2245 #1919; https://docs.rs/ironrdp-rdpeudp-tokio
- sspi-rs: https://github.com/Devolutions/sspi-rs , https://docs.rs/sspi
- openh264: https://docs.rs/crate/openh264 ; rusty_h264: https://docs.rs/rusty_h264
- NVENC: https://docs.rs/crate/shiguredo_nvcodec
- Capture: https://docs.rs/crate/windows-capture , https://docs.rs/crate/rusty-duplication
- Input: https://github.com/enigo-rs/enigo
- winrdp (IronRDP fork, experimental UDP): https://github.com/AKolenda/winrdp
