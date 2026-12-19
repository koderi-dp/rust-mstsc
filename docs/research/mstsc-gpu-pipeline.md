# mstsc GPU Pipeline — Reverse-Engineering Findings

**Target:** `C:\Windows\System32\mstscax.dll` 10.0.26100.8875, SHA-256
`18b3aa9c5aeaa45e498199e7e0269e4574bc927b677d08b667a89b6de286ccce`.

**Method.** Static only. I carved the 20 compiled Direct3D shader blobs (`DXBC`)
embedded in the DLL and disassembled them with the system `d3dcompiler_47.dll`
(`D3DDisassemble`), and extracted the DLL's diagnostic strings. Shader
arithmetic below is **observed** bytecode. The description of how stages are
chained is **inferred** from class names and error strings; no session was run.

---

## 1. Pipeline shape

```
H.264/HEVC NAL data (RDPGFX AVC420 / AVC444 / HEVC)
   │
   ├─ hardware: Media Foundation H.264/HEVC decoder MFT on a D3D11 device
   │            (DXVA, via MFCreateDXGIDeviceManager, low-latency mode)
   └─ software: MF decoder on CPU, or the built-in CPU codec path
   ▼
NV12 textures (separate luma R8 and chroma R8G8 views)
   ▼
Pixel shaders: YUV→RGB, AVC444 chroma merge, QP-driven deblock   (section 2)
   ▼
OffscreenSurface (one D3D11 texture per RDPGFX surface, layered compose)
   ▼
Presenter: DXGI swap chain, preferably a DirectComposition swap chain
           (HWndSurfacePresenterDComp), D2D for overlays/cursor
```

Evidence, by stage:

- **Device.** `D3D11CreateDevice` is called with
  `D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT`, and
  the client retries without video support if that fails. The adapter
  description is logged (`DXGI Adapter Description: %s.`).
- **Decode.** `CLSID_CMSH264DecoderMFT`, `MFCreateDXGIDeviceManager`,
  `MFCreateDXGISurfaceBuffer`, `ID3D11VideoDevice`, `CreateVideoDecoder`,
  `DecompressDXVA`, `HevcDecoderError_InitDecoderSetLowLatencyFail`. HEVC has a
  parallel decoder with 420 and 444 variants and both DXVA and CPU paths.
- **Fallback rule.** `"AVC hardware decoding was disabled by lack of hardware
  color conversion"`: hardware decode is only used when the colour conversion
  can also stay on the GPU. Otherwise the whole path drops to CPU.
- **Colour conversion has two back ends.** Shader conversion
  (`…ShaderColorConversionFail`) and the video processor
  (`CLSID_VideoProcessorMFT`, `…XvpColorConversionFail`).
- **Surfaces.** `OffscreenSurface`, `RdpSurfaceDecoder`,
  `RdpSurfaceDecoderFactory`, `MapOffscreenSurfaceToOutput`,
  `MapOffscreenSurfaceToScaledOutput`, `MapOffscreenSurfaceToWindow` (RemoteApp).
- **Present.** `CreateSwapChainForComposition`, `DCompositionCreateDevice2`,
  `HWndSurfacePresenter::ThreadProcWaitAndRetryPresent` (a dedicated thread
  that retries a failed present), `FrameBufferRedirectionPresenter`, and a GDI
  fallback for layered RemoteApp windows (`UpdateLayeredWindow`).
- **Flow control and telemetry.** `DecodeQueueDepth`, `FrameAcknowledged`,
  `FrameAckAlwaysOn`, `ClxDelayFrameAck`, QoE frame ack, `AVSync`.

---

## 2. The shaders (observed bytecode)

All are Shader Model 4.0 (`ps_4_0` / `vs_4_0`), so they run on any D3D10-class
GPU. The first five also carry a D3D9 (`Aon9`) fallback.

| # | File offset | Kind | What it does |
|---|---|---|---|
| 00–01 | 0x784420, 0x7846e0 | PS | Plain textured blit |
| 02 | 0x7849f0 | PS | 4-tap rotated-grid supersample (offsets ±0.375/±0.125 of a pixel, ×0.25): smooth downscale |
| 03 | 0x784fb0 | PS | Solid colour fill |
| 04 | 0x7851d0 | VS | Vertex shader for the above |
| 05, 07 | 0x7fcc30, 0x7fdbc0 | PS | QP-driven deblock, with and without a stage-1 passthrough input |
| 09, 10 | 0x7fed60, 0x7ff940 | PS | AVC444 chroma merge with half-width offsets and reconstruction filter (with/without alpha) |
| 11 | 0x8004d0 | PS | AVC444 chroma merge, 4-entry column table |
| 13, 14 | 0x800e70, 0x801820 | PS | AVC444 variants (with/without alpha) |
| 18, 19 | 0x8028a0, 0x802ce0 | PS | NV12 → RGB (with/without alpha from a separate RGBA texture) |
| 06, 08, 12, 15–17 | — | VS | Full-screen quad vertex shaders |

### 2.1 NV12 → RGB (shaders 18, 19)

Integer texel loads (`ld`, no filtering). Chroma is read at `floor(pos / 2)`,
so chroma is point-sampled, not interpolated. Then:

```
R = Y + 1.5742 * (V - 0.5)
G = Y - 0.1875 * (U - 0.5) - 0.4688 * (V - 0.5)
B = Y + 1.8555 * (U - 0.5)
```

Luma has no `-16/255` offset and no 1.164 gain, so this is **full-range
BT.709**. A server that encodes limited-range or BT.601 will show a colour
shift against this client; our encoder must signal and produce BT.709 full
range, and our client shader should use these constants for parity.

### 2.2 AVC444 chroma merge (shaders 09–11, 13, 14)

Inputs are two decoded NV12 frames: `InputLumaY`/`InputLumaUV` (main view) and
`InputChromaY`/`InputChromaUV` (auxiliary view), plus constants
`InputYWidthDiv2` and `InputUVWidthDiv2`. The shader rebuilds full-resolution
U and V per pixel:

- Pixel parity (`x & 1`, `y & 1`) selects where each chroma sample comes from:
  the main view's 4:2:0 chroma, the auxiliary view's luma plane (which carries
  the extra chroma samples, U in the left half and V offset by
  `InputYWidthDiv2`), or the auxiliary view's chroma plane (selected by
  `x & 3`, offset by `InputUVWidthDiv2`).
- For the even/even pixel it applies the reverse filter
  `4 * mainChroma − (three neighbouring aux samples)`, and keeps that result
  only where it differs from the main-view value by more than `0.117647`
  (= 30/255). This matches the chroma reconstruction threshold in MS-RDPEGFX.
- A per-vertex flag (`TEXCOORD.x > 0`) turns the merge off, so regions that
  only received a luma frame are converted as plain 4:2:0.

Result: mstsc does the 4:4:4 reconstruction entirely on the GPU, in one pass
combined with colour conversion.

### 2.3 QP-driven deblocking (shaders 05, 07)

Not part of the RDP specs; this is a client-side quality filter. For flagged
pixels (`TEXCOORD.y > 0`) the shader reads 8 texels in a column, rows −4 to +3.
Per colour channel, if `max − min < InputQpScale * 2/255`, it outputs the
8-tap average; otherwise it keeps the original texel. So flat areas with
blocking steps are smoothed and real edges are kept, with strength driven by
the encoder's quantisation parameter. The QP values come from the bitstream
metadata (`BuildQualityMap`, `GetRectangleQPs`, `NumRectsQPs`). The two stages
(`ProcessDX11_Stage1`, `Stage2`) suggest separate passes, likely one per
direction (inferred).

---

## 3. What this means for the Rust client

1. **Keep decode → convert → present on the GPU, no CPU readback.** Decode to
   NV12 D3D11 textures (Media Foundation or D3D11 video decoder through the
   `windows` crate), convert in a pixel shader, present through a flip-model
   swap chain. This is the same shape as mstsc; our speed gain comes from fewer
   intermediate surfaces and less thread hopping, not a different design.
2. **Port three shaders.** NV12→RGB with the BT.709 full-range constants, the
   AVC444 merge, and optionally the QP deblock. They are short (17 to 95
   instructions) and translate directly to HLSL or WGSL.
3. **wgpu vs raw D3D11.** Corrected after a follow-up search (see doc 02,
   section 6): wgpu can take externally decoded frames without a CPU copy,
   either from the `gpu-video` crate (Vulkan Video, frames arrive as wgpu
   textures) or by importing a shared D3D texture through
   `create_texture_from_hal`. So wgpu is a viable renderer with hardware
   decode. Raw D3D11 via the `windows` crate remains the most compatible
   fallback. This is a decision for the plan.
4. **Mirror the fallback ladder.** Hardware decode + shader conversion →
   hardware decode + video processor → software decode. Decide per session at
   capability time, and advertise AVC/HEVC caps only if the chosen path works.
5. **Present resilience.** mstsc has a wait-and-retry present thread and
   device-loss handling. We need the same: recreate device and swap chain on
   `DXGI_ERROR_DEVICE_REMOVED` without dropping the RDP session.
6. **Frame acks are tied to the decode queue.** `DecodeQueueDepth` feeds the
   frame acknowledge, which is how the server paces its encoder. Getting this
   right matters more for smoothness than raw decode speed.

## 4. What this means for the Rust server

- Encode H.264 as **BT.709 full range**, with the SPS VUI saying so.
- For AVC444, the server must produce the main and auxiliary views in the
  layout the client shader expects (spec digest in doc 04).
- Sending per-region QP in the AVC420 metablock lets Microsoft's client run its
  deblock filter properly; sending wrong QP values will over- or under-smooth.

## 5. Not established

- The exact order and direction of the two deblock stages.
- Shaders 09 and 10 are the AVC444**v2** merge: their half-width and
  quarter-width offsets, factor 4 and 30/255 threshold match MS-RDPEGFX
  3.3.8.3.3 (doc 04, B.6). Shaders 11, 13 and 14 are not yet matched to v1 or
  to another variant.
- Swap-chain parameters (flip model, buffer count, tearing flag) and the vsync
  policy. These need decompilation of `HWndSurfacePresenter` or a live trace.
