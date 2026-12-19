# Historical measurement tables

Extracted from the original implementation records at `2d7af99`. See the [verification log](verification.md) for equipment, dates and limitations. These are historical observations, independent of current acceptance criteria.

## Plan 3 · Measure before changing anything

Fork commit `e00a841d`: one debug line per graphics frame (`Frame done`: codecs, H.264
  bytes, decode, convert and total time, regions), and one when the decoder is created.
- Here: `--log-graphics` also raises `rmstsc_frames`, which reports once a second what the
  session loop applied, what was dropped, and what the window uploaded and presented.
- Measured against the test VM with `testufo.com` running in the session (release build,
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

## Plan 3 · Get the server to send what it sends to mstsc

Frame rate: the host's default was the cap. The user set `DWMFRAMEINTERVAL` = 15
  (`HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations`) on the VM and
  restarted it (2026-12-10). Same measurement afterwards, 1280 x 720, release build:

| | Headless | Window |
|---|---|---|
| Frames from the server | 67 per second | 65 per second |
| Time in IronRDP per frame | 1.7 ms median, 3.6 ms at p90 | 2.6 ms median, 3.9 ms at p90 |
| Uploads and presents | | 70 to 96 per second; upload 0.2 ms, present under 0.5 ms each |
| H.264 | none | none |

| Advertised | Server confirmed | Codecs received |
|---|---|---|
| as IronRDP does (small cache) | 10.7 | ClearCodec, Progressive |
| without the small-cache flag | 10.7 | ClearCodec, Progressive |
| only 8.1 with AVC420 | 8.0 | ClearCodec, Progressive |
| only 10.0 | 10.0 | ClearCodec, Progressive |
| 10.3 to 10.7 with `AVC_THIN_CLIENT` | 10.7 | AVC444v2 for every frame |

| Version | Flags |
|---|---|
| 8.0, 8.1, 10.0, 10.2 | `0x02` (small cache) |
| 10.3 | `0x40` (AVC thin client) |
| 10.4, 10.5, 10.6 | `0x42` (small cache, AVC thin client) |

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

## Plan 3 · Hardware decode, picture still read back

| | GPU decode | CPU decode |
|---|---|---|
| Decode per frame, median | 12.0 ms, 12.0 ms | 6.3 ms, 6.3 ms |
| Decode per frame, p90 | 13.1 ms, 12.8 ms | 7.0 ms, 7.0 ms |
| Total in IronRDP per frame, median | 12.5 ms | 6.7 ms |

## Plan 3 · Picture stays on the GPU

  **How fast the GPU really is**, per AVC444-like pair of pictures, median:

| | Desktop-like | Heavy (every frame changes) |
|---|---|---|
| GPU, picture stays on the GPU, fed back to back | 6.0 to 6.7 ms | 5.9 ms |
| GPU, picture stays on the GPU, **paced at 63 per second** | **12.8 ms** | **12.5 ms** |
| GPU with read-back (task 3), paced | 18.6 ms | 21.5 ms |
| CPU decoder, paced | 9.0 ms | 37.8 ms |
| CPU time used by the process per pair: GPU without read-back / CPU decoder | 0.4 ms / 24 ms | 0.4 ms / 56 ms |

| | CPU composition | `--gpu-compose` |
|---|---|---|
| H.264 decode per frame (CPU) | 6.5 ms | 6.5 ms |
| Conversion per frame (CPU) | 0.4 ms | none |
| Total in IronRDP per frame | 7.0 ms median, 7.7 ms at p90 | 7.3 ms median, 8.0 ms at p90 |
| Of that, calls into the compositor | | about 0.9 ms (copy and upload of the planes) |
| Framebuffer copy and texture upload | about 0.3 ms per frame | none |
| Present per redraw | about 0.6 ms | about 0.4 ms |
| Warnings or errors | none | none |

| | CPU decode, planes uploaded | `--gpu-decode`, pictures stay on the GPU |
|---|---|---|
| Backend | Vulkan | DirectX 12 |
| Time in the decoder call per frame | 6.4 ms median, 7.0 ms at p90 | 0.3 ms median, 0.7 ms at p90 |
| Total in IronRDP per frame (session thread) | 7.2 ms median, 7.8 ms at p90 | 0.8 ms median, 1.5 ms at p90 |
| Of that, calls into the compositor | about 0.75 ms | about 0.5 ms |
| Present per redraw | about 0.35 ms | about 0.37 ms |
| Frames composed from GPU pictures | 0 of 84 per second | 88 of 88 per second |
| Warnings or errors | none | none |

## Plan 3 · AVC444 merge in a shader, and mstsc's deblock filter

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
- UDP repeated, CPU against GPU decode (2026-12-11; same Settings scroll for 35 s, full
  screen 2880 x 1800, `--h264 --gpu-compose --udp`, no frame dumps, two runs each, alternating):

| | CPU decode | `--gpu-decode` |
|---|---|---|
| Frames per second received (whole run) | 50.9 and 53.5 | 41.6 and 58.4 |
| While scrolling steadily | 56 to 74 | 60 to 80 |
| Quality 44 / 72 / 86 / 100 | 12 % / 29 % / 43 % / 16 % | 0 % / 0 to 1 % / 67 to 79 % / 20 to 32 % |
| Decoder call per frame, median / p90 | 8.6 to 9.5 ms / 10.4 to 13.5 ms | 0.3 to 0.7 ms / 0.5 to 1.8 ms |
| Total on the session thread, median / p90 | 10.0 to 10.5 ms / 14.7 to 16.4 ms | 0.7 to 2.0 ms / 1.1 to 4.7 ms |

## Plan 3 · Fallbacks and device loss

| Mode | Display rebuilt in | Session | Picture after |
|---|---|---|---|
| Default | 140 ms (Vulkan) | stayed connected | identical to before in the still part |
| `--gpu-compose` | 125 ms, composing again after 361 ms | resumed once, no prompt | correct desktop |
| `--gpu-compose --gpu-decode` | 73 ms (DirectX 12), composing again after 327 ms | resumed once, no prompt | correct desktop, GPU pictures again |

## Plan 4 · UDP transport during the opt-in trial

The `udp` feature of `ironrdp-client` is enabled. `Target.udp: Option<UdpOffer>`; `--udp` in
  both binaries, `--udp-version <1|2|3>` in the headless client.
- Measured against the test VM (headless, 20 to 25 s each, 2026-12-10):

| Offer | UDP transport | Time to connect |
|---|---|---|
| UDP off | not tried | 0.2 s |
| version 3 (IronRDP's default) | handshake timeout, falls back to TCP | 10.1 s |
| version 1 | handshake timeout, falls back to TCP | 10.2 s |
| version 2 | established | 0.2 s |

## Plan 5 · Standalone encoding

Encode time measured 2026-12-12 (release, synthetic dense text scrolling 24 rows a frame, from a
texture on the GPU, conversion included; `gpu_encode_speed` and the fork's `encode_speed`):
- Intel Iris Xe (`nuck10`, over SSH: Direct3D 11 and the hardware MFT work in session 0, screen
  capture does not): 2560 x 1600 median 9.1 ms (95th 11.9), about 24 KB a frame at QP 30, 87
  frames per second back to back; 1920 x 1080 6.7 ms (95th 8.5), 16 KB, 141 per second. Sharp
  pass as an ordinary frame at QP 16: 16.6 ms and 13.2 ms. Intel keeps refining an unchanged
  picture after the sharp pass (156 KB for the same picture again at 2560 x 1600; a 64 x 16
  change then 78 KB). Software MFT on its CPU: 24.8 ms and 14.1 ms.
- Qualcomm Adreno X2-90 (the laptop): 2560 x 1600 median 8.0 ms (95th 9.6), 21 KB; 1920 x 1080
  4.2 ms, 14 KB; a 64 x 16 change 4 to 5 ms and 4 to 7 KB. Software MFT 6.6 ms and 4.5 ms.
- Against OpenH264 on the laptop: 43 to 55 ms per ordinary frame at 2560 x 1600, and
  99 ms on average on `nuck10` in a real session.
