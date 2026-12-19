# Architecture

The headless and windowed clients share a supervisor. It classifies connection
outcomes and owns retry budgets. IronRDP owns protocol negotiation and session
cookies. The GUI keeps its window and reconnect overlay during transport loss.

```mermaid
flowchart LR
  CLI[Headless] --> S[Session supervisor]
  GUI[Window] --> S
  S --> R[Resilience policy]
  S --> I[IronRDP adapter]
  I --> G[GPU composition or software fallback]
  G --> GUI
  I <-->|RDP| H[Windows RDP host or rmstsc-server]
```

Crates under [crates](../crates/)

| Crate | Role |
|---|---|
| `rmstsc-resilience` | Pure reconnect policy: backoff, retry-or-stop rules, budgets. Std only. |
| `rmstsc-session` | Supervisor, IronRDP adapter, end-to-end tests. |
| `rmstsc-chaos` | TCP and UDP fault-injection proxy for tests. |
| `rmstsc-wire` | Versioned messages and limits alongside RDP inside QUIC, without I/O. |
| `rmstsc` | Headless command-line client with metrics. |
| `rmstsc-input` | winit keys and mouse to RDP input events. |
| `rmstsc-render` | wgpu renderer: the desktop texture, scaling and dimming in a shader. |
| `rmstsc-platform` | OS adapters, one module per OS plus fallbacks: saved passwords, clipboard, system keys, fonts, accent colour; for the server: screen capture, input injection, the account check, display power, the GPU encoder, sound capture, the server clipboard. The only crate that may contain `unsafe`. |
| `rmstsc-gui` | Windowed client: winit window, egui overlay (dialog, reconnect card, toolbar). |
| `rmstsc-server` | The server. As a Windows service (plan 6) it gives each logon a Windows session of its own through Windows' Remote Desktop service, with helper processes in the session for the screen, input, clipboard and sound; run directly (plan 5) it shares the session it runs in. OS-agnostic core on `ironrdp-server`, end-to-end tests with our client. |

## Design decisions

- **Plans 1 and 4.** Retry transport loss with backoff and an outage budget.
  A short interruption can preserve TCP. Route restoration wakes retries.
  UDP negotiation runs alongside the connection. Preserve TCP fallback.
- **Plan 2.** Keep focus, modifier state and remembered credentials under
  client control. Use scaling where remote resize would trigger reconnect.
- **Plan 3.** Prefer Media Foundation decoding into D3D11 textures shared
  with the DirectX 12 renderer. The GUI composes on the GPU where supported.
  Headless GPU readback has different costs. Verify the actual display path
  and retain software fallback. See [GPU research](research/mstsc-gpu-pipeline.md).
- **Plan 5.** Standalone mode shares the interactive Windows desktop on
  port 3390. Windows validates the sharing account. Keep test credentials
  confined to tests. The native encoder lives in the fork. Start with
  AVC420 and measure cost before expanding codec negotiation.
- **Plan 6.** The installed service uses a separate listener on 3391,
  protocol provider and display driver. Session agents handle capture,
  input, clipboard and sound. Keep desktop privileges separate from user
  data. Pause clipboard and audio while locked. Native and custom session
  providers require logoff before switching. See the [reference](reference.md#server).

## Proposals and evidence

[QUIC](QUIC.md) is available when both endpoints opt in. Treat the [GNOME design](GNOME.md) as a feasibility proposal.
See [verification](verification.md) for what actually ran and the
[historical design material](https://github.com/koderi-dp/rust-mstsc/tree/2d7af99a975fcdcacbb8450a36e672d5fde3816d/docs) for original plan context.

### Transport trade-offs

The early design explored QUIC datagrams with repair data. The implementation
in PR #12 instead uses per-frame streams and discards stale frames. Preserve
separate latency-sensitive input, reliable clipboard and control, an eventual
sharp refresh for text and a bounded TCP fallback. A 75-second pause is
different from reconnecting after the peer has ended the session. Test both.
Measure congestion, frame age and quality before considering datagram repair,
audio changes or relay support. Treat third-party implementations as
comparison targets and respect their licenses.
