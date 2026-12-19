# Benchmark protocol

The [Plan 8 milestone](https://github.com/koderi-dp/rust-mstsc/milestone/7)
tracks measurement work. This protocol is a proposed comparison method.
See [verification](verification.md) for historical results.

1. Record client and server revisions, fork pin, OS, CPU, GPU and driver,
   power state, resolution, scale, frame cap, codec, bitrate and network.
   Build release binaries with `cargo build --release --locked`. Validate
   the actual negotiated path using the [reference](reference.md).
2. Compare the GUI and mstsc against the same host. Test our server separately
   with both clients. Treat Sunshine and Moonlight as a streaming comparison.
   Record differences in desktop session, quality and hardware paths.
3. Warm up, then repeat each workload at least three times with alternating
   order. Use the same static text, scrolling, moving windows, video and
   large paste during input. Include a sustained run and an idle interval.
4. Repeat on LAN and controlled bandwidth, RTT, jitter and loss conditions.
   Test blocked UDP, 10 s and 75 s cuts and switching interfaces. Use
   a dedicated lab and restore network settings afterwards.
5. Collect startup to first usable frame, disconnect detection and reconnect,
   frame interval, encode and decode time, dropped frames, bytes, CPU, GPU,
   RSS, VRAM and power. Use hardware timing or a high-speed camera for
   input-to-photon. Keep application timestamps separate. Compare text
   sharpness and capture matched frames before interpreting throughput.

For each run, publish raw samples where safe, duration, repetitions, median,
p95, worst stalls, failures, measurement overhead and unavailable counters.
Compare changes against the same baseline. The historical 60 FPS and
3–5 ms LAN round trip are targets on specific hardware. They are distinct
from input latency and do not establish universal acceptance thresholds.
