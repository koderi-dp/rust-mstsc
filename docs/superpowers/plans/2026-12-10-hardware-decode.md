# Plan 3: Hardware decode

> **Status: started (2026-12-10).** Task 1 is done: the client keeps up, the server sends 32
> frames per second and no H.264. Task 2 found both causes (a host setting, and a capability flag
> IronRDP does not send). Tasks 3 to 6 are an outline.

**Goal (the user's, 2026-12-10):** 60 frames per second with GPU decode, and a 3 to 5 ms round
trip, against the test VM. mstsc on the same machine and host: 38 FPS, AVC decoded on the GPU,
3 ms over UDP.

**Where we are:** about 5 frames per second while dragging a window (plan 2 check, 1280 x 800).
H.264 is decoded by Microsoft's decoder without a D3D device, so on the CPU.

## What the code does today (read 2026-12-10, fork commit `8802edec`)

The server confirms graphics capability 10.7 with AVC420 and AVC444, so it sends H.264. One
picture then takes this path, all on the CPU:

| # | Step | Where |
|---|---|---|
| 1 | Decode: `CLSID_MSH264DecoderMFT`, no D3D manager, `MF_LOW_LATENCY` set. The session loop waits for it | `ironrdp-egfx-native/src/media_foundation.rs` |
| 2 | Copy the whole NV12 picture out of the sample | same, `sample_bytes` |
| 3 | Split NV12 into Y, U, V planes, newly allocated each frame | same, `nv12_to_yuv420` |
| 4 | YUV to RGBA per region, one pixel at a time (AVC444: view merge first) | `ironrdp-egfx/src/decode.rs`, `avc444.rs` |
| 5 | Copy into the surface canvas | `ironrdp-egfx/src/client/compositor.rs` |
| 6 | Copy out of the canvas at EndFrame | same, `materialize` |
| 7 | Copy into the session framebuffer | `ironrdp-session` `DecodedImage::apply_rgba32` |
| 8 | Repack RGBA to `0x00RRGGBB` words, one new buffer per damage region | `ironrdp-client/src/rdp.rs` `pack_desktop_update` |
| 9 | Copy into our `SharedFramebuffer` under a mutex | `rmstsc-session/src/framebuffer.rs` |
| 10 | `write_texture` of the bounding box of everything dirty | `rmstsc-render/src/renderer.rs` |

Other facts that matter:

- The frame acknowledgement goes out when IronRDP has processed EndFrame, before the picture
  reaches us. It reports no queue depth. The embedder cannot influence it.
- No layer between the decoder and the application can carry a GPU texture: every type is an
  owned CPU buffer, and `ironrdp-client` hard-codes its graphics handler. Replacing the decoder
  alone cannot give a texture at the wgpu end.
- Nothing measures decode time. The window's "Frame rate" counts our redraws, and the headless
  `frames` counts damage-region events, so neither is the server's frame rate.
- A 1280 x 720 picture is 3.7 MB as RGBA. Ten copies of that do not explain 5 frames per second
  on this CPU, so something else is likely involved (decoder latency, the 1 s decode wait,
  pacing by acknowledgements, dropped `FrameReady` events). Task 1 is there to find out.

## Task 1: Measure before changing anything

- [x] Fork commit `e00a841d`: one debug line per graphics frame (`Frame done`: codecs, H.264
  bytes, decode, convert and total time, regions), and one when the decoder is created.
- [x] Here: `--log-graphics` also raises `rmstsc_frames`, which reports once a second what the
  session loop applied, what was dropped, and what the window uploaded and presented.
- [x] Measured against the test VM with `testufo.com` running in the session (release build,
  1280 x 720, 20 to 25 s, 2026-12-10):

  | | Headless | Window |
  |---|---|---|
  | Frames from the server | 32 per second, steady | 32 per second, steady |
  | Codecs in those frames | ClearCodec, RemoteFX Progressive, cache and surface copies | the same |
  | H.264 | none (0 bytes) | none |
  | Time in IronRDP per frame | 0.6 ms median, 1.0 ms at p90 | 3.5 ms median, 4.2 ms at p90 |
  | Copy into our framebuffer | about 1 ms per second in total | not separately read |
  | Texture upload | | 0.3 ms per frame, 0.7 ms at most |
  | Present | | under 1 ms per frame once running; Vulkan, Mailbox |
  | Frames shown | | 32 to 35 per second: every frame the server sent |

  **Result: the client is not the limit.** It shows every frame the server sends and spends
  under 5 ms on each. The server sends 32 frames per second (testufo in the VM reports the same
  32) and no H.264 at all, although it confirmed AVC420 and AVC444. To mstsc the same server
  sends AVC at 38 frames per second (user's screenshot).
- [ ] Not explained: in the window run the server sent almost nothing for about 5 s shortly
  after connecting (0 to 6 frames per second), then ran steadily. Not seen headless.
- [ ] Not measured: larger sizes than 1280 x 720; the 5 frames per second seen while dragging a
  window in plan 2 (a debug build then, release now); `wgpu` picks Vulkan on this machine, not
  DirectX 12, which matters for task 4.

## Task 2: Get the server to send what it sends to mstsc

Hardware decode cannot help while no H.264 arrives, so this comes first.

- [x] Frame rate: the host's default was the cap. The user set `DWMFRAMEINTERVAL` = 15
  (`HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations`) on the VM and
  restarted it (2026-12-10). Same measurement afterwards, 1280 x 720, release build:

  | | Headless | Window |
  |---|---|---|
  | Frames from the server | 67 per second | 65 per second |
  | Time in IronRDP per frame | 1.7 ms median, 3.6 ms at p90 | 2.6 ms median, 3.9 ms at p90 |
  | Uploads and presents | | 70 to 96 per second; upload 0.2 ms, present under 0.5 ms each |
  | H.264 | none | none |

  So at this size the client shows 60 frames per second and more without H.264 and without the
  GPU decoding anything. Not checked: larger sizes, full-screen video, what the eye sees
  (stutter, tearing); the numbers are counts from the log.
- [ ] Not explained: one window run, started right after a headless session ended, received 26
  frames in its first second and then nothing for 23 s. The next run was normal. The 5 s gap in
  the first measurement may be the same thing.
- [x] Codec: found (2026-12-10). The host sends H.264 when the client sets the
  `AVC_THIN_CLIENT` flag (0x40) in its graphics capability sets (versions 10.3 and later).
  IronRDP never sets it. Tried with a throwaway build that changed only the advertised sets,
  headless, 1280 x 720, 12 s each, testufo running:

  | Advertised | Server confirmed | Codecs received |
  |---|---|---|
  | as IronRDP does (small cache) | 10.7 | ClearCodec, Progressive |
  | without the small-cache flag | 10.7 | ClearCodec, Progressive |
  | only 8.1 with AVC420 | 8.0 | ClearCodec, Progressive |
  | only 10.0 | 10.0 | ClearCodec, Progressive |
  | 10.3 to 10.7 with `AVC_THIN_CLIENT` | 10.7 | AVC444v2 for every frame |

  Also without effect: `--udp`, 1920 x 1080, a 70 s session.
  With the flag: 63 frames per second, 2.7 kB of H.264 per frame at the median, decode 1.5 ms
  median and 2.7 ms at p90 (Microsoft's decoder on the CPU), conversion 0.1 ms, 1.7 ms in total.
- [x] mstsc sets the same flag (the user's static analysis of `mstscax.dll` 10.0.26100,
  SHA-256 `18b3aa9c…ccce`, 2026-12-10). Its capability builder sets `AVC_THINCLIENT` (0x40)
  when H.264 is enabled for the session and `AVC_DISABLE` (0x20) when it is not, per version
  where the version's descriptor allows the flag. Reported as allowed for 10.6, 10.7 and two
  versions beyond the public specification, 11.1 (`0x000B0101`) and 11.2 (`0x000B0200`); mstsc
  knows twelve versions in all. Its flag names also include `HEVC_ENABLE` (0x400),
  `WATERMARK_DISABLE` (0x200) and `SCP_DISABLE` (0x100).
  In a default session with H.264 on, mstsc advertises eight sets in one message (same
  analysis, read from the builder's loop and the per-version masks):

  | Version | Flags |
  |---|---|
  | 8.0, 8.1, 10.0, 10.2 | `0x02` (small cache) |
  | 10.3 | `0x40` (AVC thin client) |
  | 10.4, 10.5, 10.6 | `0x42` (small cache, AVC thin client) |

  It skips 10.1, 10.7, 11.1 and 11.2, so 10.6 is the highest it offers. It never sets the 8.1
  `AVC420_ENABLED` bit. With H.264 off, `0x40` becomes `0x20` (AVC disabled).
- [ ] Not checked: the picture itself. IronRDP's AVC444 path carries a note that pairing the two
  views is untested, so colours and sharpness need a look in the window before this is a default.
- [x] Fork commit `1305c1f3`: `ConfigBuilder::with_graphics_capabilities` lets the embedder
  supply the sets; without it nothing changes. Here: `--h264` in both clients advertises
  mstsc's eight sets. Off by default until the picture has been looked at.
- [x] Measured at the laptop's screen size, 2880 x 1800, headless, release build, 15 s each,
  testufo running (2026-12-10):

  | | Without `--h264` | With `--h264` |
  |---|---|---|
  | Server confirmed | 10.7 | 10.6, thin client |
  | Codecs | ClearCodec, Progressive | AVC444v2, every frame |
  | Frames from the server | 70 per second | 63 per second |
  | Received in 15 s | 15.1 MB | 2.5 MB |
  | Decode per frame | (not separately timed) | 6.6 ms median, 7.6 ms at p90, on the CPU |
  | Conversion per frame | | 0.3 ms |
  | Total in IronRDP per frame | 1.6 ms median, 3.2 ms at p90 | 7.0 ms median, 8.1 ms at p90 |
  | Frame notifications dropped | about 240 per second | none |

  H.264 needs a sixth of the bandwidth and costs about 7 ms of CPU per frame at this size,
  which is 40% of one core at 63 frames per second and inside the 16 ms a frame may take. This
  7 ms is what hardware decode (task 3) can remove.
- [x] The user looked at the window with `--h264` at 2880 x 1800 (2026-12-10, 140 s): picture
  otherwise fine; visible "waves" running top to bottom when content changes, which the user has
  also seen in mstsc. Taken to be the server's refinement in strips, not checked further.
  mstsc smooths the unrefined state with its QP-driven deblock shader (doc 03, 2.3), which we
  do not have (task 5). In that run: AVC444v2 only, decode 6.6 ms median on the CPU, upload
  about 0.9 ms, present about 3 ms, 80 to 89 frames per second while testufo was visible, no
  warnings.
- [ ] Not explained: stretches of 10 to 18 s without any frame in that run; the user did not
  report a frozen picture, so possibly just a still screen.

## Task 3: Hardware decode, picture still read back

- [x] Fork commit `2e8b9e82`: the Media Foundation decoder takes a D3D11 device
  (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`) through an `IMFDXGIDeviceManager` when the embedder asks
  (`MediaFoundationOptions { hardware: HardwareDecode::Auto }`), reads each picture back with
  `IMF2DBuffer2::Lock2DSize`, and builds a CPU decoder instead when any setup step fails. The
  default for other embedders is unchanged (CPU).
- [x] Tested on the Snapdragon laptop's GPU: pictures are bit-exact with the CPU decoder's
  (maximum difference 0 in the visible area, 12 access units each at 1920 x 1080 and
  1366 x 768), and each access unit returns its own picture. Limit: the test streams are
  baseline profile, which never reorders frames.
- [x] Here: `Target.decode` (`Cpu` by default, `Gpu`), `--gpu-decode` in both clients.
- [x] Measured against the test VM (2026-12-10; 2880 x 1800, headless, release build, AVC444v2,
  testufo visible, 63 frames per second, two runs of 15 s and about 930 frames each):

  | | GPU decode | CPU decode |
  |---|---|---|
  | Decode per frame, median | 12.0 ms, 12.0 ms | 6.3 ms, 6.3 ms |
  | Decode per frame, p90 | 13.1 ms, 12.8 ms | 7.0 ms, 7.0 ms |
  | Total in IronRDP per frame, median | 12.5 ms | 6.7 ms |

  **With read-back the GPU path is about twice as slow as the CPU here**, so the CPU is the
  default and the GPU is opt-in. An earlier run with a nearly still screen gave the same
  figures. Likely reasons, not separated: an AVC444 frame is two pictures, so two round trips
  to the GPU and two read-backs per frame; and the wait for the GPU dominates (the copy itself
  is about 0.2 ms). The agent's synthetic runs at the same size: desktop-like content GPU 8 to
  10 ms against CPU about 10 ms; heavy content (every frame changes, 40 Mbit/s) GPU 8 to 11 ms
  against CPU 22 ms.
- [ ] Not done: a measurement with heavy content from a real host (full-screen video), where
  the synthetic runs say the GPU wins. Device loss is reported as an error and not recovered
  (task 6).

Task 3 by itself does not make the client faster. It is the decoder half of task 4, where the
picture is not read back.

## Task 4: Picture stays on the GPU

What the code allows today (read 2026-12-10, fork `2e8b9e82`, wgpu 30.0.2):

- IronRDP's compositor cannot be switched off, its handler receives only finished RGBA, and
  `ironrdp-client` does not let the embedder supply a handler. The handler is not told about
  StartFrame, the pixels of imported cache entries, QP values, or the AVC444 views.
- AVC444 keeps a full-resolution Y, U, V picture per surface between frames, because a
  luma-only or chroma-only update merges with what is stored. On the GPU that is a set of
  textures per surface and a merge shader, not just "the latest NV12 picture".
- The decoder copies every picture to memory and never reads the texture's array slice index.
  Its textures come from Media Foundation's pool and are not created shareable.
- `wgpu` picks Vulkan here because it tries Vulkan first and our window does not ask for a
  backend. DirectX 12 is one field. On DirectX 12 wgpu 30 has what an import needs:
  `texture_from_raw` for an `ID3D12Resource`, NV12 with per-plane views (sampling only), and a
  queue wait on a foreign fence. The `windows` crate is one version (0.62.2) everywhere.

Design chosen from that:

- **Transport:** on the decoder's D3D11 device, copy the decoded slice into a texture of our
  own, created shareable (NV12, one slice, NT handle), and signal a shared fence. The renderer,
  on DirectX 12, opens each such texture once, waits on the fence, and samples the two planes.
  One GPU-to-GPU copy instead of a read-back; the decoder's slice is free at once.
- **IronRDP:** a pluggable command sink (the user, 2026-12-10: fork changes are fine if they
  are pluggable). The embedder supplies a handler that receives every graphics command with
  full data and an opaque GPU picture from the decoder, and IronRDP then does not compose. Our
  client implements the surfaces as textures.
- **Unsafe code** for the import goes into `rmstsc-platform` (Windows module), which gains
  `wgpu` and the Direct3D features.

Steps:

- [x] 4a. Proof on this GPU (2026-12-10; throwaway project outside both repositories;
  Snapdragon X2 Elite, Adreno X2-90, 2880 x 1800, synthetic streams from Windows' own encoder).

  **The transport works.** Decoder output (a 2880 x 1808 texture, one slice) copied with one
  `CopySubresourceRegion` into a shared NV12 texture, a shared fence signalled on D3D11 and
  waited on through wgpu-hal's `add_wait_fence`, the texture opened with
  `ID3D12Device::OpenSharedHandle`, wrapped with `texture_from_raw` and
  `create_texture_from_hal` (initial state `RESOURCE`, so wgpu emits no barrier), planes viewed
  as `R8Unorm` and `Rg8Unorm`, and a shader doing IronRDP's integer arithmetic. 300 pictures
  each of two streams: bit-exact with the CPU conversion, each picture its own. Without the
  fence wait 299 of 300 pictures were the previous picture. Decoder and wgpu were on the same
  adapter. No step needed a workaround.

  **How fast the GPU really is**, per AVC444-like pair of pictures, median:

  | | Desktop-like | Heavy (every frame changes) |
  |---|---|---|
  | GPU, picture stays on the GPU, fed back to back | 6.0 to 6.7 ms | 5.9 ms |
  | GPU, picture stays on the GPU, **paced at 63 per second** | **12.8 ms** | **12.5 ms** |
  | GPU with read-back (task 3), paced | 18.6 ms | 21.5 ms |
  | CPU decoder, paced | 9.0 ms | 37.8 ms |
  | CPU time used by the process per pair: GPU without read-back / CPU decoder | 0.4 ms / 24 ms | 0.4 ms / 56 ms |

  The GPU needs about 6 ms for a pair when it is kept busy and about 12 ms at 63 frames per
  second: the chip lowers its clock between frames (same curve for both contents, unchanged by
  loading the CPU cores; mains power, Balanced plan). So the 12 ms of task 3 was mostly this,
  not the read-back. `ProcessOutput` returns in 0.15 ms; the decode finishes later on the video
  engine, and decodes overlap (425 pictures per second flat out).

  **Reading:** for desktop content on this machine, keeping the picture on the GPU does not
  show a frame sooner than CPU decode (about 12.7 ms against 6.3 ms in the product); it saves
  the CPU (0.4 ms against 24 ms of CPU time per frame, which at 63 frames per second is more
  than one core). For heavy content it is the only path that holds 63 frames per second.

  **A defect found on the way:** the Adreno's hardware H.264 decoder decodes one of the four
  test streams wrongly (518 of 600 pictures differ from the CPU decoder, and the GPU is the one
  further from the source; damage starts partway down a picture and persists until refreshed).
  The other three are bit-exact. Cause unknown. It applies to `--gpu-decode` as merged.

  Limits: the streams are synthetic and baseline profile, not what a Windows host sends; the
  desktop-like stream is a single view; untried ways to keep the GPU's clock up (power mode,
  the renderer's own load); nothing was presented to a screen.
- [x] 4b. Decided by the user (2026-12-10): build all of task 4, for the CPU relief and for
  video; research what is known about the Snapdragon X2's decoder and alternatives; and keep in
  mind that the client will run on other computers, not only this laptop.

  What that means for the design: **the composition on the GPU must not depend on the GPU
  decoder.** The client's surfaces, the colour conversion and the AVC444 merge are plain wgpu
  and WGSL and run on every backend (DirectX 12, Vulkan, Metal). A picture enters either as
  three planes decoded on the CPU and uploaded, or, on Windows with DirectX 12, as a shared
  texture from the GPU decoder. So every machine gets the conversion and the copies off the
  CPU, and the GPU decoder is an extra that can be switched per machine (it stays off by
  default while the Adreno defect is unexplained).
- [x] Research on the web (2026-12-10; sources in the session, the reliable ones are Chromium's
  GPU driver bug list and Moonlight's D3D11VA renderer source):
  - Nothing published matches the Adreno decode defect, and no Qualcomm driver note mentions a
    decode fix. Our streams are large (2880 x 1800 is H.264 level 5.0 or higher), which few
    programs feed this decoder. Unreported, as far as could be found.
  - Nothing published on a GPU lowering its clock between frames and adding decode latency, and
    no documented remedy. `SetGPUThreadPriority` is a scheduling hint, not a clock control.
  - Sharing decoded NV12 between D3D11 and D3D12 has driver bugs elsewhere too: Chromium works
    around corruption on some Intel GPUs and on AMD (shared decoder output textures), and
    around Intel drivers that decode wrongly into array textures. Moonlight copies the slice
    out on every vendor except Intel and excludes Qualcomm from its shared-device path.
  - Importing D3D11 textures and fences into Vulkan is reported unsupported on the Adreno
    X1-85, so DirectX 12 is the right backend for the import here.
  - D3D12 video decode outputs an ordinary D3D12 texture (no sharing step at all); Qualcomm's
    support for it is unknown. Vulkan Video does not exist on Qualcomm or Intel on Windows.
  - HEVC over RDP is documented only for Azure Virtual Desktop hosts with an NVIDIA GPU and
    Microsoft's own clients; AV1 is not in Microsoft's protocol.

  Consequences: the GPU decoder is a per-machine option with CPU decode as the fallback, never
  the only path; the decoder-independent compositor above is what every machine gets; the copy
  to our own texture (not binding the decoder's array) is kept. To try later: D3D12 video
  decode, `CODECAPI_AVLowLatencyMode`, whether a busy renderer keeps the GPU's clock up.
- [x] 4c. Fork commits `f0d3e479` and `79d588b4`: external composition. The embedder supplies
  the graphics handler (`ConfigBuilder::with_graphics_handler`); IronRDP then composes nothing
  and hands over every command: StartFrame, RGBA for the non-H.264 codecs, alpha values, and
  for H.264 the raw regions, QP values, the AVC444 layout and view kind, and the decoder's
  picture unconverted (planes, or an opaque picture a GPU decoder may return). Not supported in
  that mode: the persistent bitmap cache, RemoteApp window updates.
- [x] 4d. `rmstsc_render::compositor`: surfaces, cache and output as textures; upload, fill,
  copy, alpha; AVC420 conversion and the AVC444 v1/v2 merge with per-surface Y, U, V state in
  WGSL. Bit-exact with IronRDP's CPU arithmetic in the tests on a software adapter and on the
  Adreno under Vulkan and DirectX 12. Back to back at 2880 x 1800, AVC444v2: 2.5 to 2.9 ms per
  full-surface frame, 1.1 ms for a 200 x 200 change, of which 1.0 ms is uploading the planes.
- [x] 4e, first half: `--gpu-compose` in the window. `rmstsc-session` has a plain-data
  `GraphicsSink`; the window implements it with the compositor and shows its output texture.
  Pictures are still decoded on the CPU and uploaded as planes. A randomised test sends the same
  commands through IronRDP's CPU compositor and through ours: colours are equal on every frame.
  Known difference: an Alpha command whose rectangle misses the surface does not reach the
  handler (a gap in the fork's external mode; not visible, alpha is not displayed).
- [x] First run against the test VM (2026-12-11; window, full screen 2880 x 1800, `--h264`,
  release build, 22 s each, about 80 frames per second from the server in both):

  | | CPU composition | `--gpu-compose` |
  |---|---|---|
  | H.264 decode per frame (CPU) | 6.5 ms | 6.5 ms |
  | Conversion per frame (CPU) | 0.4 ms | none |
  | Total in IronRDP per frame | 7.0 ms median, 7.7 ms at p90 | 7.3 ms median, 8.0 ms at p90 |
  | Of that, calls into the compositor | | about 0.9 ms (copy and upload of the planes) |
  | Framebuffer copy and texture upload | about 0.3 ms per frame | none |
  | Present per redraw | about 0.6 ms | about 0.4 ms |
  | Warnings or errors | none | none |

  **It works against the real host and costs about the same as before for this content.** With
  testufo only small regions change, so the conversion it removes was small, and uploading two
  full pictures' planes costs as much. The CPU relief has to come from the other half: pictures
  that never leave the GPU. Full-screen changes (video), where CPU conversion of 5 million
  pixels per frame is expensive, are not measured yet. The picture has not been looked at.
- [x] 4e, second half. Fork commit `aa5fc68b`: the Media Foundation decoder can return each
  picture in a shared NV12 texture (a pool of up to 8, reused only when no picture refers to
  it; beyond that the picture is read back as planes) with a shared fence, on the adapter the
  embedder names; it becomes a CPU decoder when any part of the setup fails.
  `rmstsc-platform` imports texture and fence into wgpu on DirectX 12 (the only new `unsafe`,
  9 blocks, each tested). With `--gpu-compose --gpu-decode` on Windows the window runs on
  DirectX 12 and the sink hands GPU pictures to the compositor as NV12 views; any missing piece
  logs one warning and the session runs with CPU-decoded planes. End-to-end test with real
  H.264 through decoder, IronRDP, adapter, sink and compositor: output equal to the CPU-decoded
  path, maximum difference 0, AVC420 and AVC444v2.
- [x] 4f, numbers (2026-12-11; window, full screen 2880 x 1800, `--h264 --gpu-compose`,
  release build, 22 s each, testufo, 81 frames per second from the server in both runs):

  | | CPU decode, planes uploaded | `--gpu-decode`, pictures stay on the GPU |
  |---|---|---|
  | Backend | Vulkan | DirectX 12 |
  | Time in the decoder call per frame | 6.4 ms median, 7.0 ms at p90 | 0.3 ms median, 0.7 ms at p90 |
  | Total in IronRDP per frame (session thread) | 7.2 ms median, 7.8 ms at p90 | 0.8 ms median, 1.5 ms at p90 |
  | Of that, calls into the compositor | about 0.75 ms | about 0.5 ms |
  | Present per redraw | about 0.35 ms | about 0.37 ms |
  | Frames composed from GPU pictures | 0 of 84 per second | 88 of 88 per second |
  | Warnings or errors | none | none |

  The session thread's work per frame drops from about 7 ms to under 1 ms. These are times on
  the CPU side; when the GPU has finished a frame is not in these lines (4a measured about
  12 ms per pair of pictures at this pace on this chip, so the picture probably appears later
  than with CPU decode, while the CPU does almost nothing).
- [x] 4f, the picture (2026-12-11). `rmstsc-gui --dump-frames DIR --dump-at SECONDS` writes the
  texture being shown (session resolution, before scaling and overlay) to PNG and exits. Seven
  full-screen runs against the test VM with testufo, 2880 x 1800, `--h264`: CPU composition
  twice, `--gpu-compose` twice, `--gpu-compose --gpu-decode` three times.
  - Looked at: all three modes show the same, correct desktop (colours, text, no black or stale
    areas).
  - Compared pixel by pixel in the still parts (rows 0 to 600 and 1000 to 1700, leaving out the
    animation strip): **a CPU run and a GPU-decode run are identical, 0 differing pixels.**
  - The remote screen itself has two states between connections: 1153 pixels in the browser's
    tab and address bar (rows 16 to 156, at most 15 of 255) and 3 pixels lower down differ, and
    that difference appears between two runs of the same mode as often as between modes
    (CPU against CPU: 0; GPU against GPU: 1153; CPU against planes: 0 once, 1153 once). So it
    is the host's picture, not ours.
  - Within a run, two dumps three seconds apart are identical outside the animation.
  Limits: one page, mostly still; the animation strip itself cannot be compared between runs.
- [ ] 4f, still open: process CPU time and time to picture on the GPU path; full-screen video;
  other GPUs (NVIDIA, Intel, AMD: none available here; web research lists driver bugs in
  D3D11/D3D12 NV12 sharing on some Intel and AMD GPUs).
- Known risks carried: the Adreno decoder decodes one synthetic stream wrongly (4a); on this
  driver a shared texture first opened after its decoder was destroyed held garbage in about 1
  of 12 test runs (the pipeline never does that); with a surface whose width is not a multiple
  of 16, AVC444v2's auxiliary view reads decoder padding that may differ between CPU and GPU
  decoders (not tested); `wgpu` is now built for the headless client too, through
  `rmstsc-platform`.

## Task 5: AVC444 merge in a shader, and mstsc's deblock filter

The deblock filter is wanted, not optional (the user, 2026-12-10, after seeing the refinement
waves).

- [x] AVC444 merge in a shader: done in task 4 (the compositor), exact against IronRDP's CPU
  implementation.
- [x] What mstsc's filter is (static analysis of `mstscax.dll` 10.0.28000.3779 ARM64,
  SHA-256 `d18411ff…e969b8`, 2026-12-11; shaders read in full, native code read as ARM64
  disassembly, no decompiler). This corrects doc 03, sections 2.3 and 5:
  - The threshold is fixed: `InputQpScale` is the constant 18.0 in an immutable buffer, so a
    channel is smoothed when the range of its 8 taps is below 36/255. It is not derived from QP.
  - Two passes on the BGRA picture after colour conversion and the AVC444 merge: horizontal
    (taps x-4..x+3) into an intermediate texture, then vertical (y-4..y+3). Per channel: mean of
    the 8 taps if `max - min < threshold`, else the centre tap; alpha untouched. A 4-pixel
    border of the rectangle is passed through.
  - What switches it on: the first rectangle of the frame whose luma-stream `qualityVal` has
    bit 0 set and whose QP is 30 or more. Only that rectangle is filtered, all of it, not only
    block edges. Under 16 x 16 mstsc fails the frame. Nothing is kept between frames.
  - Only in the AVC444 hardware-decode path. No registry or policy switch, no CPU equivalent,
    no other post-processing shader.
- [x] What the host sends (2026-12-11, test VM, testufo full screen 2880 x 1800, 23 s, 1983
  AVC444v2 pictures, 13,299 luma rectangles; `rmstsc_frames` line `Quant quality`, new):
  QP 22 to 38, 93 % of rectangles at 30 or more; `qualityVal` only 44, 72, 86 and 100, never
  odd; the progressive bit on 13 % of rectangles. **Rectangles meeting mstsc's condition: 0.**
  So a faithful copy of mstsc's filter would never run on this content.
  With a YouTube video playing in the page (not full screen; the user started it; 22 s, 1282
  pictures, 159,714 rectangles, 55 frames per second): the same, QP 22 to 38, `qualityVal`
  44, 72 and 100 only, **0 rectangles meeting the condition**. Not tried: video in full screen. Open in the measurement: the line reported
  no auxiliary-stream rectangles at all, which needs checking against how AVC444v2 PDUs with
  only a chroma stream are counted.
- What the values do show: the refinement itself. A changed area arrives at quality 44 (QP 38)
  and is re-sent at 72 and then 100 (QP 22), which is the "wave". A filter of our own could use
  exactly that: smooth a rectangle while its quality is below 100, stop when it reaches 100.
- [x] Decision (the user, 2026-12-11): build our own filter keyed on quality below 100, as an
  option. No ready-made open-source filter fits (FFmpeg's are CPU and mostly GPL; mpv's and
  libplacebo's are GLSL for another pipeline and know nothing of RDP's rectangles).
- [x] `--smooth-coarse` (with `--gpu-compose`; `--smooth-debug` tints where it is active). A
  per-surface mask marks pixels whose latest H.264 luma picture had quality below 100; their
  output goes through mstsc's two-pass 8-tap rule in integer arithmetic (average when the range
  of a channel is below the threshold, default 36; 4-pixel border unfiltered). The stored
  surface is not changed; uploads, fills and final-quality pictures clear the mask, copies
  carry it. Exact against a CPU reference in tests. Cost on the Adreno X2-90: about 1.5 ms of
  GPU time for a fully masked 2880 x 1800 surface, nothing when off.
- [x] First look against the test VM (2026-12-11, YouTube video in the page, 2880 x 1800):
  the mask covers the video area and nothing else (about 2 million pixels masked, 60 to 90
  million pixels filtered per second), no warnings, frame times unchanged. Same frame with and
  without the filter (the rule applied offline to an unfiltered dump, 640 x 360 crop):
  - threshold 36 (mstsc's): blocks in flat areas (a car window, a wall) are gone, strong edges
    and subtitles stay sharp, but fine texture is visibly blurred (masonry joints, a face):
    81 % of pixels changed, mean change 3.1 of 255;
  - threshold 14: the blocks in flat areas are still removed and most texture is kept: 64 % of
    pixels changed, mean change 1.5.
  Judged by the agent from still pictures, not in motion and not by the user yet.
- [x] `--smooth-threshold N` (default 36). `--remote-keys` (scripted key input to the remote
  session, for unattended runs) works against the VM: the client opened a Wikipedia page in the
  VM's browser and scrolled it up and down by itself.
- [x] Text while scrolling (2026-12-11, same VM): the mask covers the text that has just
  scrolled in (2 to 5 million pixels) and empties when scrolling stops. Same frame with and
  without the filter (rule applied offline to an unfiltered dump taken mid-scroll): letters are
  not blurred at either threshold (their contrast is far above it); the filter only removes the
  faint noise around letters. Threshold 36 changes 31 % of pixels by 1.2 of 255 on average,
  threshold 14 changes 20 % by 0.4. Judged by the agent from still pictures.
- [x] The user's look in motion (2026-12-11): no visible difference with the filter at either
  threshold; the artefacts are most visible when scrolling Settings in dark mode.
- [x] That case reproduced unattended (`--remote-keys` now also takes `move:`, `click` and
  `wheel:`; Settings > Installed apps on the VM, wheel up and down, dumps mid-scroll):
  - With `--h264` the flat dark background arrives as patches of 16-pixel blocks that differ by
    1 to 3 levels of 255 (quality 44, QP 38), plus ringing around text. The mask covers the
    whole scrolling area, so the filter does run, but an 8-tap average only turns each step into
    a short ramp; the patches stay. A wider flat-area filter (deband style, radius 4 to 16,
    tried offline) reduces them a little and does not remove them.
  - Without `--h264` (the default: Progressive and ClearCodec) the same background is clean
    mid-scroll; there the coarse stage shows as blurred text that sharpens, not as blocks.
  - The same scroll with `--gpu-decode` (DirectX 12, all pictures from the GPU decoder) shows
    the same kind of block patches mid-scroll as CPU decode; they are in the stream, not made
    by either decoder. (Different moments of the scroll, so compared by kind, not pixel by
    pixel.)
  So the blocks are the H.264 encoder's coarse first pass on the host, and a client-side
  filter does not hide them. mstsc always takes H.264 from this host, which fits the user
  having seen the same waves there.
- [x] `--smooth-coarse` stays as an experimental option, off by default (the user,
  2026-12-11): it removes blocks in video at the cost of texture and does nothing useful for
  dark flat areas.
- [x] The user compared with mstsc at 60 frames per second against the same host
  (2026-12-11): the blocks are not there. mstsc connects with the UDP transport; we use TCP
  unless `--udp` is given. Same Settings scroll, `--h264 --gpu-compose`, 26 s each:

  | | TCP | `--udp` |
  |---|---|---|
  | Quality of the luma rectangles: 44 / 72 / 86 / 100 | 94.6 % / 2.6 % / 0 % / 2.8 % | 30.0 % / 27.2 % / 26.1 % / 16.8 % |
  | Mean QP | 37.3 | 30.0 |
  | Frames per second received | 46.6 | 28.3 |
  | Flat dark background mid-scroll | block patches | clean in the three dumps looked at |

  So the transport decides how coarse the host's first pass is: over TCP it almost never
  leaves quality 44 while the content moves. The cost seen here is the frame rate, 28 against
  47 frames per second; whether that is the host sending fewer, larger frames or our UDP path
  being slow is not known yet. One run each.
- [x] UDP repeated, CPU against GPU decode (2026-12-11; same Settings scroll for 35 s, full
  screen 2880 x 1800, `--h264 --gpu-compose --udp`, no frame dumps, two runs each, alternating):

  | | CPU decode | `--gpu-decode` |
  |---|---|---|
  | Frames per second received (whole run) | 50.9 and 53.5 | 41.6 and 58.4 |
  | While scrolling steadily | 56 to 74 | 60 to 80 |
  | Quality 44 / 72 / 86 / 100 | 12 % / 29 % / 43 % / 16 % | 0 % / 0 to 1 % / 67 to 79 % / 20 to 32 % |
  | Decoder call per frame, median / p90 | 8.6 to 9.5 ms / 10.4 to 13.5 ms | 0.3 to 0.7 ms / 0.5 to 1.8 ms |
  | Total on the session thread, median / p90 | 10.0 to 10.5 ms / 14.7 to 16.4 ms | 0.7 to 2.0 ms / 1.1 to 4.7 ms |

  The 28 frames per second of the first UDP run did not repeat (that run wrote six frame
  dumps, each stalling the window); a look by the user in between also averaged 27 with
  stretches at 60 to 70, on content not recorded. With finer pictures the CPU decoder needs
  9 ms instead of 6.4 ms and sits at the edge of a 16 ms frame; with GPU decode the client
  answers in about 1 ms and the host stops using quality 44 at all. One GPU run had a 6 s
  stretch at 6 to 8 frames per second, not explained. So over UDP the GPU path is the one that
  reaches the goal: 60 frames per second or more, first passes at quality 86.
- [ ] Open: whether `--h264` should stay off by
  default for desktop work; whether the host can be made to start at a higher quality (image
  quality policy on the host, or what the client reports for bandwidth; the host-side analysis
  is with the user).

## Task 6: Fallbacks and device loss

- [x] Device loss (2026-12-11). Before, the window only logged it and then showed nothing or
  panicked. Now:
  - Default mode: device, surface, renderer and egui are rebuilt and the framebuffer uploaded
    again; the session is not touched.
  - `--gpu-compose`: the picture existed only on the lost device, so the window rebuilds the
    device and asks the supervisor for a display reset: the connection is broken on purpose and
    resumed with the reconnect cookie (the same path as a network drop; the server resends
    everything). That resume is answered at once and does not use an attempt or a backoff; if
    it fails, the real error decides, and a wrong password is still never retried (tests). The
    reconnect card shows "The graphics device was reset" meanwhile. A lighter way without a
    reconnect does not exist at the pinned IronRDP (no refresh request, and cache slots and
    surfaces would stay lost).
  - `--gpu-compose --gpu-decode`: the decoder is created per connection against the current
    device, so the resumed connection shares textures with the new one; if it cannot, H.264 is
    decoded on the CPU and uploaded as planes, with one warning (this also replaces the old
    start-up fallback of GPU decode with read-back).
  - Ladder on every build: the backend in use, the platform's other backends, the software
    adapter, else exit with an error. Three losses within 60 s step down: GPU pictures off,
    then software adapter only, then exit.
  - wgpu's default uncaptured-error handler (a panic) is replaced; egui's buffer upload is
    guarded.
- [x] Tried against the test VM with `--debug-lose-device-at 6` (destroys the device 6 s after
  connecting), full screen 2880 x 1800, `--h264`, dumps before and 14 s after:

  | Mode | Display rebuilt in | Session | Picture after |
  |---|---|---|---|
  | Default | 140 ms (Vulkan) | stayed connected | identical to before in the still part |
  | `--gpu-compose` | 125 ms, composing again after 361 ms | resumed once, no prompt | correct desktop |
  | `--gpu-compose --gpu-decode` | 73 ms (DirectX 12), composing again after 327 ms | resumed once, no prompt | correct desktop, GPU pictures again |

  No panic, exit code 0 in all three.
- Not tested: a real driver reset or `DXGI_ERROR_DEVICE_REMOVED` (only `device.destroy()`),
  docking, a changed adapter, the decoder's own D3D11 device dying, repeated loss against a
  host (the step-down is unit-tested), `--gpu-decode` without `--gpu-compose` (no special
  handling). A session already running with `--gpu-compose` cannot fall back to IronRDP's CPU
  compositor without a new login; its last rung is our compositor on the software adapter.

## Task 7: Verification and docs

NVIDIA and Intel machines are not available here; the Snapdragon laptop is. Linux (VA-API or
Vulkan Video) and macOS follow the Windows work and are not part of this plan's first pass.

Closed 2026-12-11. Results are in `docs/verification.md` ("Plan 3"). Work done after task 6 that
was not planned here, all so that a double click needs no options: `rmstsc-gui` became a
GUI-subsystem program that attaches to its parent's console; the window is shown only after its
first frame; an untrusted certificate is asked about in the window; UDP is set up alongside the
connection (fork commit `015d3fe6`) and is on by default; H.264, GPU composition and GPU decode are
chosen automatically with a fallback for each (`crates/rmstsc-gui/src/path.rs`).

Put off on purpose (the user, 2026-12-11), none of it blocking daily use:

- H.264 decode on the CPU slowed from 10 to 14 ms per frame to 50 to 100 ms for the last 10 s of
  one run while the laptop was on battery. Suspected: Windows throttling the process. Not
  confirmed. GPU decode in the same test was not affected.
- One 6 s stretch at 6 to 8 frames per second with GPU decode over UDP. Not explained.
- A real driver reset during a session (only `--debug-lose-device-at` was run).
- The Adreno decoder's wrong output on one of four synthetic streams (task 4a). GPU decode is the
  default there all the same: no wrong picture was seen against the real host.
- GPU decode on NVIDIA, Intel and AMD. Linux and macOS decode.

## Decisions

1. **Measure first.** Done; it moved the first problem to the server side (task 2).
2. **How far to go on the GPU.** Task 3 keeps IronRDP's structure and costs one read-back per
   frame. Task 4 is mstsc's design and the roadmap's "zero-copy", and means carrying a larger
   change in our fork. The user (2026-12-10): a fork change is fine if it is pluggable, so task 4
   is designed as an interface the embedder implements, not as a rewrite inside IronRDP.
3. **AVC444.** While only the CPU can merge the views, it may be cheaper to negotiate AVC420
   only. The embedder cannot restrict that today. Proposed: decide from task 1's numbers.
