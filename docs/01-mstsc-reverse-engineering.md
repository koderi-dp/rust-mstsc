# How `mstsc` Works — Reverse-Engineering Findings

**Goal:** understand Microsoft's RDP client so we can build a better one in Rust —
more stable, faster, and resilient to disconnects.

**Target analyzed**
- `C:\Windows\System32\mstsc.exe` — 1,114,112 bytes (the UI/launcher)
- `C:\Windows\System32\mstscax.dll` — 9,170,944 bytes (the actual RDP engine)
  - SHA-256 `18b3aa9c5aeaa45e498199e7e0269e4574bc927b677d08b667a89b6de286ccce`
  - Version `10.0.26100.8875` (Windows 11 24H2), amd64, PE32+

**Method / confidence.** Findings below come from the PE import table (REA
`inspect_pe_imports`), the PE export directory (REA `inspect_native_exports`),
and ASCII+UTF‑16 string extraction of `mstscax.dll`. These are **static
observations** of the shipped binary. Where I map a symbol to a protocol
behavior, that is an **inference** cross-referenced to Microsoft's public Open
Specifications (MS-RDPBCGR, MS-RDPEUDP, MS-RDPEMT, MS-RDPEGFX, etc.). No code
was executed and no live RDP session was traced. Internal class/function names
(`CRdpUdpTransport`, `CTSAutoReconnectionHandler`, …) are Microsoft's own
symbols left in the binary — strong evidence of structure, but not proof of
runtime reachability.

---

## 1. Top-level architecture

`mstsc.exe` is **not** where RDP lives. It is a thin Win32 host that parses
`.rdp` files / command line, builds the UI (connection bar, multimon, settings)
and instantiates the real engine, the COM/ActiveX control in `mstscax.dll`
(the "Microsoft RDP Client Control", a.k.a. the `MsTscAx` / `MsRdpClient`
object).

`mstscax.dll` exports only **5 symbols** — the standard COM in-proc server
entry points (`DllGetClassObject`, `DllCanUnloadNow`, `DllRegisterServer`,
`DllUnregisterServer`, `DllMain`). Everything else is reached through **COM
interfaces** (`IMsRdpClient*`, `IMsRdpClientAdvancedSettings*`, …), not a flat
C API.

**Configuration is a typed property bag.** The engine is driven by hundreds of
`TS_PROP_CORE_*` / `TS_PROP_WIN32CORE_*` properties — e.g.
`TS_PROP_CORE_SERVERNAME`, `TS_PROP_CORE_USE_MULTITRANSPORTS`,
`TS_PROP_CORE_ENABLE_CREDSSP_SUPPORT`, `TS_PROP_CORE_USE_RDSTLS`,
`TS_PROP_CORE_DISABLE_AVC_HARDWARE_DECODE`,
`TS_PROP_WIN32CORE_INPUT_MIN_SEND_INTERVAL`. This property catalog is, in
effect, the client's public configuration surface and a ready-made checklist of
features a replacement must cover.

> **Rust implication.** We don't need to replicate COM/ActiveX. The protocol is
> public; the value is a clean, native implementation of the *wire protocol* and
> the *transport/resilience logic*, with a modern API instead of a property bag.

---

## 2. Dependency map (what subsystems the engine uses)

The **static** import table of `mstscax.dll` is deliberately thin — only core
DLLs are hard-linked:

| DLL | APIs | Role |
|---|---:|---|
| KERNEL32 | 285 | threads, I/O, sync |
| USER32 | 216 | windows, input |
| msvcrt | 116 | CRT |
| GDI32 | 93 | legacy drawing |
| ntdll | 27 | low-level |
| DEVOBJ / setupapi | 22 | device redirection (PnP) |
| ncrypt | 9 | CNG: smart-card / credential keys (`NCryptSignHash`, `NCryptExportKey`) |
| SHLWAPI, SHCORE, VERSION, UIAutomationCore, IMM32, pdh | — | shell/util/telemetry/IME |

Everything protocol-critical is **loaded dynamically** (`LoadLibrary` /
delay-load), proven by DLL-name strings and load-failure messages in the
binary. These are the real dependencies, grouped by function:

- **Network transport:** `WS2_32` (Winsock/TCP), `IPHLPAPI`, plus the UDP stack
  (`RdpNanoTransport.dll`, `RdpNano.dll`) and gateway HTTP (`WINHTTP`,
  `WININET`). A telling log string:
  `"Failed to loadLibrary RdpNanoTransport.dll for URCP. Fall back to UDP v2"`.
- **Security / auth:** `SECUR32` + `sspicli` (SSPI → CredSSP/NLA, Kerberos,
  NTLM), `SCHANNEL` (TLS), `bcrypt` + `ncrypt` + `crypt32` (CNG crypto, certs),
  `WINSCARD` (smart card), `WebAuthn.dll` (FIDO redirection), `samcli`, `srpapi`.
- **Graphics decode / present:** `d3d11`, `dxgi`, `d2d1`, `dcomp`
  (DirectComposition), `DWrite`, `GDIPLUS` — GPU-accelerated present path.
- **Video codecs:** `mfplat`, `Mf.dll`, `Mfreadwrite` — Media Foundation for
  H.264/H.265 decode (hardware DXVA + software fallback).
- **Audio:** `WINMM`, `MSACM32`, `AVRT` (MMCSS), audio-redirection channels.
- **Device/resource redirection:** `rdpdr.dll` (drives/printers/ports/smartcard),
  `spoolss`/`PRNTVPT` (printing), `TSWorkspace.dll` / `rdclientax.dll` /
  `rdcomp.dll` (RemoteApp/workspace), `RdpCdvPortRedirect.dll`.

> **Rust implication.** This is the full "surface area" budget. A v1 Rust client
> can lean on OS libraries the same way (SSPI via `windows` crate, Media
> Foundation / DXVA for decode, Winsock for TCP) and add the UDP/gateway
> transports incrementally. The crypto and codec work is the part you do **not**
> want to reinvent — bind to the platform.

---

## 3. Transport stack — the heart of "resilient to disconnects"

mstsc runs a **multi-transport** architecture (MS-RDPEMT / MS-RDPEUDP), not a
single TCP socket. Evidence (class and log symbols):

- **Primary TCP** via Winsock — the main RDP channel (MS-RDPBCGR).
- **RDP-UDP / URCP** — a whole UDP transport subsystem:
  `CRdpUdpTransport`, `CRdpUdpConnection`, `CRdpUdpStream`, `CRdpUdpTimer`,
  `CRdpUdpLocalEndpoint`, `"$URCP: Enter Slow Start"` (URCP = UDP Reliable
  Connection Protocol, a TCP-like congestion-controlled reliable layer over
  UDP), plus a **lossy** path (`CRdpUdpLossyTransport_CreateInstance`,
  `AUDIO_PLAYBACK_LOSSY_DVC`) with **forward error correction** (`FEC Q` symbols).
- **ICE / NAT traversal:** `CRDPUDPICECandidateList`, `IRdpNanoIceWrapper`,
  `TS_PROP_CORE_ICETRANSPORT` — candidate gathering for peer connectivity.
- **Gateway / WebSocket:** `WINHTTP`, `CreateOutChannelOrWebSocketRequest`,
  `Sec-WebSocket-Protocol`, `/remoteDesktopGateway/`, gateway auth-cookie
  handling (RD Gateway tunneling over HTTPS, and a WebSocket fallback via
  `RdpNano.dll`).
- **Fallback chain is explicit:** `ClxMultiTransportInitiateRequest`,
  `OnMultiTransportDisconnected`, `DisableUDPTransport`, and the
  "Fall back to UDP v2" log line show mstsc negotiates the best transport and
  **degrades gracefully** when one fails.

So the "main transport" (TCP) and side transports (reliable UDP for graphics,
lossy UDP for audio/video) run together, and the client is built to lose a side
transport without killing the session (`TS_PROP_CORE_IGNORE_MAIN_TRANSPORT_CLOSE`,
`TS_PROP_CORE_MAIN_TRANSPORT_REDIRECT_DATA`).

> **Rust implication — this is our biggest differentiation opportunity.** A
> careful async transport layer (tokio) with: (a) TCP + RDP-UDP in parallel,
> (b) health-checked failover between them, (c) tunable keepalive/timeouts, and
> (d) a clean state machine around transport loss, is exactly where "more stable
> / fewer disconnects" is won. Rust's ownership model and `tokio`'s cancellation
> make the race-prone reconnect/teardown logic (where native clients historically
> have bugs) much safer.

---

## 4. Auto-reconnect (ARC) — session survival across a dropped link

mstsc implements RDP **Auto-Reconnect** (MS-RDPBCGR "Auto-Reconnect"):

- On connect, the server issues a **Server Auto-Reconnect Cookie** (an ARC
  packet with random bits + logon id). Evidence:
  `GetAutoReconnectCookieBytes`, `SetAutoReconnectCookie`,
  `OnAutoReconnectCookie`, `ResetAutoReconnectCookie`,
  `GetRDSTLSAutoReconnectCookieCredential`.
- On an unexpected drop, the client **silently re-establishes** the session
  using that cookie instead of re-prompting for credentials:
  `CTSAutoReconnectionHandler`, `ConnectionHandler::OnAutoReconnecting
  DisconnectReason=0x%x, AttemptCount: %d`, `OnAutoReconnected`,
  `AutoReconnectStatusPacket` (`TS_AUTORECONNECT_STATUS_PDU`),
  `MaxAutoReconnectAttempts` / `MaxReconnectAttempts`, `CAutoReconnectUI`.
- A dedicated path drops the link to force reconnection:
  `AutoReconnectionHandler::ARCNetworkDisconnected ... DropLink(TRUE)`.
- Separate **idle detection / keepalive**: `CIdleDetector`,
  `CIdleSynchronizer` (force-sends input to keep the session alive),
  `Tcp::KeepAliveTimeout`, HTTP `Keep-Alive` handlers for the gateway path,
  `TS_PROP_CORE_IH_MINUTES_TO_IDLE_TIMEOUT`.
- Rich **disconnect diagnostics**: `exDiscReason*` enumeration, plus telemetry
  fields `TimeToDetectDisconnectActual/Nominal`, `DisconnectCode`,
  `DisconnectProxyCode`, `DisconnectReason`.

> **Rust implication.** ARC is a protocol feature, not magic — we can implement
> the same cookie flow and go further: persist the ARC cookie, add exponential
> backoff + jitter, keep the UI responsive ("reconnecting…") without tearing
> down decoder/channel state, and make keepalive/idle timers first-class and
> configurable. This is the second big win for "immune to disconnects."

---

## 5. Security / authentication layers

Negotiated in this rough order (MS-RDPBCGR security):

- **NLA / CredSSP** (`CREDSSP`, `CredSSP-EX`, `EnableCredSspSupport`,
  `TS_PROP_CORE_ENABLE_CREDSSP_SUPPORT`, `TS_PROP_CORE_SERVER_REQUIRES_NLA`) —
  SSPI-based pre-auth over TLS, with Kerberos/NTLM under it
  (`AllowSavedCredentialsWhenNTLMOnly`, `RDGClientForceNtlm`).
- **TLS / SChannel** (`Schannel`, TLS record-type logging strings) — the
  outer channel; `TS_PROP_CORE_USE_SSL_SECURITY_LAYER`.
- **RDSTLS** (`CanNegotiateRDSTLS`, `CreateRDSTLSPKEncryptedPassword`,
  `RDSTLSSymmetricKey`, `TS_PROP_CORE_USE_RDSTLS`) — the RDS-specific TLS
  variant used with redirection / Azure Virtual Desktop.
- **Standard RDP Security** (legacy RC4/licensing) still present:
  `MSLicensing` registry store, `SL_STATE_LICENSING`, licensing timers.
- **Credential redirection / SSO:** smart card (`WINSCARD`,
  `PASSWORD_IS_SC_PIN`), WebAuthn, AAD/Kerberos
  (`AADKerberosServerObjectNotCreated`), `TS_PROP_CORE_REDIRECTED_AUTHENTICATION`.

> **Rust implication.** On Windows, call SSPI/Schannel through the `windows`
> crate rather than reimplementing CredSSP/NLA — this is the correct, secure, and
> least-effort path, and it's where a from-scratch TLS/CredSSP stack would be a
> liability. Legacy Standard RDP Security can be dropped from a modern client.

---

## 6. Graphics & codecs (the "faster" axis)

mstsc supports the full modern graphics pipeline (MS-RDPEGFX over the `rdpgfx`
dynamic channel):

- **H.264/AVC**: `AVC420`, `AVC444 v1`, `AVC444 v2` (luma+chroma split),
  decoded via **DXVA hardware** (`AVC decompress with DXVA`) with Media
  Foundation software fallback (`TS_PROP_CORE_ENABLE_AVC_CPU_DECODE_MF`).
- **H.265/HEVC**: `RdpgfxCapsHevcEnable`, HEVC hardware + MF software decode.
- **RemoteFX Progressive** (`RDPGFX_CODECID_CAPROGRESSIVE_V1/V2`), plus legacy
  RemoteFX, NSCodec, planar/ClearCodec bitmap paths.
- **Present path**: Direct3D 11 + DXGI + Direct2D + DirectComposition
  (`HWndSurfacePresenterDComp`) — GPU compositing, not GDI blits.
- **Geometry/clipping, multimon, scaling** dynamic channels
  (`TSGEOMETRY_CHANNEL_NAME`, `TS_PROP_CORE_USE_MULTIMON`).

> **Rust implication.** Match this by binding Media Foundation (or a crate like
> `windows` + DXVA) for H.264/H.265 decode and presenting via D3D11/DXGI. Don't
> write software video decoders. "Faster" realistically comes from a leaner
> present path, fewer copies (decode → texture → swapchain), and tighter input
> latency — not from beating MF's decoder.

---

## 7. Virtual channels (feature surface)

- **Static channels (MS-RDPBCGR):** `rdpdr` (device redir), `rdpsnd` (audio
  out), `cliprdr` (clipboard), `drdynvc` (the dynamic-channel multiplexer),
  `ECHO`. Confirmed by `ChannelOnConnected for [rdpdr|rdpsnd|cliprdr|drdynvc]`.
- **Dynamic virtual channels (over `drdynvc`):** `rdpgfx` (graphics), input,
  geometry, `tsmf` (legacy multimedia redirection — `CTSMFPlayer`), RAIL /
  RemoteApp (`CGeometryPlugin`, `RemoteAppGfxRedirChannel`, hi-def RAIL),
  audio playback (reliable + lossy), port redirection.

> **Rust implication.** Build `drdynvc` + a channel trait first; each feature
> (clipboard, audio, drive redirection, RAIL) becomes an independent, testable
> module. Ship a minimal set (graphics + input + clipboard) and grow.

---

## 8. Where a Rust rewrite actually wins (and where it shouldn't try)

**Wins (play to these):**
1. **Transport resilience** — parallel TCP+UDP with health-checked failover, a
   correct reconnect/teardown state machine, configurable keepalive/backoff.
   Rust + `tokio` makes the historically bug-prone concurrency safe.
2. **Auto-reconnect UX** — persist ARC cookie, seamless resume without tearing
   down decoder/channel state, exponential backoff + jitter.
3. **Leaner present/input path** — fewer copies, lower input latency, no COM
   marshalling overhead.
4. **Clean, testable architecture** — protocol state machines with property
   tests; channels as independent modules; no ActiveX/property-bag baggage.
5. **Cross-platform potential** — the protocol is OS-agnostic; only crypto/codec
   bindings are platform-specific.

**Don't reinvent (bind to the platform / proven crates):**
- TLS, CredSSP/NLA, Kerberos/NTLM → OS SSPI/Schannel.
- H.264/H.265 decode → Media Foundation / DXVA (or a vetted decoder crate).
- Smart card / WebAuthn redirection → OS APIs.

**Prior art to study (don't start from zero):**
- **IronRDP** (Devolutions) — a mature, modular **Rust** RDP implementation.
  Likely the best foundation or reference.
- **FreeRDP** (C) — the reference open implementation; invaluable for protocol
  edge cases.
- Microsoft **Open Specifications**: MS-RDPBCGR (core), MS-RDPEMT
  (multitransport), MS-RDPEUDP / MS-RDPEUDP2 (UDP), MS-RDPEGFX (graphics),
  MS-RDPEA (audio), MS-RDPECLIP (clipboard), MS-RDPEDYC (dynamic channels).

---

## Open questions / next investigation steps (not yet done)

- Decompile `CTSAutoReconnectionHandler` and `CRdpUdpTransport` to extract the
  exact retry counts, backoff, and failover thresholds (needs a Ghidra import of
  the 9 MB DLL — heavier pass).
- Live-trace a real connection (Wireshark / REA runtime capture) to see the
  actual multitransport negotiation and ARC-on-drop sequence on the wire.
- Enumerate the full `exDiscReason*` table and `TS_PROP_*` catalog as the
  feature/config checklist for v1 scope.
