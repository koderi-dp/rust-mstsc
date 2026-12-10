# Plan 3: Hardware decode

> **Status: started (2026-12-10).** Task 1 is in progress. Tasks 3 to 6 are an outline; their
> shape depends on what task 1 measures and on decision 2 below.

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

- [ ] Fork: per graphics frame, one debug line under `ironrdp_egfx` with the frame id, the codecs
  used, the H.264 byte count, and the time spent in the decoder, in conversion, and in total
  between StartFrame and the acknowledgement.
- [ ] Here: under `--log-graphics`, time the remaining steps (9, 10 and presentation) and count
  dropped `FrameReady` events. `--log-graphics` then exists in the window too if it does not.
- [ ] A repeatable load: `testufo.com` open in the VM session, client at 1280 x 720 and at the
  size the user really works with.
- [ ] Record per step: time per frame, and frames per second sent by the server against frames
  presented. Result goes into `docs/verification.md` and decides the order of tasks 2 to 4.

## Task 2: Fix what the measurement shows on the CPU path

Only what task 1 proves. Candidates: buffer reuse and fewer copies in steps 2, 3 and 6 to 9,
`FrameReady` handling, the acknowledgement (queue depth). Each as a small fork change with a test.

## Task 3: Hardware decode, picture still read back

- [ ] Fork: the Media Foundation decoder gets a D3D11 device (`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`)
  through an `IMFDXGIDeviceManager` and `MFT_MESSAGE_SET_D3D_MANAGER`. Falls back to today's
  path when any of that fails.
- [ ] Measure again. If 60 frames per second is reached here at the user's resolution, tasks 4
  and 5 become optional (decision 2).

## Task 4: Picture stays on the GPU

The decoder's NV12 texture is shared into wgpu's DirectX 12 device
(`create_texture_from_hal`), converted in a WGSL shader with mstsc's BT.709 full-range constants
(doc 03, 2.1), and composed there. Needs a fork change that lets the embedder receive graphics
commands instead of finished pixels, because surface-to-surface copies and the bitmap cache read
pixels that H.264 produced. This is the large piece of the plan.

## Task 5: AVC444 merge in a shader, optional deblock

Doc 03, 2.2 and 2.3. Until then AVC444 stays on the CPU path or is not advertised.

## Task 6: Fallbacks and device loss

Hardware decode with shader conversion, else software decode. Recreate the device after
`DXGI_ERROR_DEVICE_REMOVED` without dropping the session.

## Task 7: Verification and docs

NVIDIA and Intel machines are not available here; the Snapdragon laptop is. Linux (VA-API or
Vulkan Video) and macOS follow the Windows work and are not part of this plan's first pass.

## Decisions

1. **Measure first, then fix the CPU path before the GPU path.** Proposed: yes.
2. **How far to go on the GPU.** Task 3 keeps IronRDP's structure and costs one read-back per
   frame. Task 4 is mstsc's design and the roadmap's "zero-copy", and means carrying a larger
   change in our fork. Proposed: decide after task 3's measurement.
3. **AVC444.** While only the CPU can merge the views, it may be cheaper to negotiate AVC420
   only. The embedder cannot restrict that today. Proposed: decide from task 1's numbers.
