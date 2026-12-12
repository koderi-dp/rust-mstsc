# Reference

Build prerequisites, every option of both clients, certificate handling, exit codes and the manual
check against a real host. The short version is in the [README](../README.md).

## Prerequisites

- Rust 1.100.1, installed automatically through `rust-toolchain.toml` (rustup).
- Both Windows targets for that toolchain, because `just check` checks both: `rustup target add aarch64-pc-windows-msvc x86_64-pc-windows-msvc` (run inside the project; the host's own target is already there).
- LLVM with `clang-cl` on PATH, needed because the rustls crypto provider (`aws-lc-sys`) is built from C for ARM64: `winget install LLVM.LLVM` (installs the native build on ARM64; add `C:\Program Files\LLVM\bin` to PATH), `scoop install llvm` (then add `%USERPROFILE%\scoop\apps\llvm\current\bin` to PATH), or the Visual Studio "C++ Clang Compiler for Windows" component. `just check` stops early with a message if `clang-cl` is missing.
- [`just`](https://github.com/casey/just) and a shell for it (Git Bash). On Windows the justfile runs `C:/Program Files/Git/bin/bash.exe` by full path, not `bash` from PATH, because on a machine with WSL that name resolves to the Linux shell. If Git is installed elsewhere, pass its bash: `just --shell <path-to-bash.exe> --shell-arg -cu check`.

On Linux (tested on Ubuntu 24.04, including WSL):

- `sudo apt install build-essential pkg-config clang cmake git rustup libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libasound2-dev libvulkan-dev mesa-vulkan-drivers vulkan-tools libva-dev vainfo mesa-utils` (the windowing, audio, Vulkan and VA-API packages are for the windowed client and hardware decode, plans 2 and 3).
- `rustup default 1.100.1` (`rust-toolchain.toml` selects it inside the project).
- `just` 1.59 or newer: `cargo install just --locked`. Ubuntu's packaged `just` is too old for this justfile.

## Build

```powershell
just check   # Windows: cargo check on x64 and ARM64, plus clippy; Linux/macOS: check and clippy for the host
just test    # unit and supervisor tests (all crates)
just e2e     # end-to-end reconnect tests against the chaos proxy (run on the host architecture)
```

## Run

The password is read only from the `RMSTSC_PASSWORD` environment variable. It is never a command-line option. The client keeps its own copy zeroed on drop, but the variable stays in the process environment (removing it needs `unsafe` in edition 2024, which the workspace forbids) and IronRDP keeps a copy in its configuration for the life of the session.

```powershell
$env:RMSTSC_PASSWORD = '<password>'
cargo run -p rmstsc -- <host> --user <name> --duration 60 --metrics metrics.json
```

Options: `--port` (3389), `--domain`, `--width` (1280), `--height` (720), `--duration` seconds (0 = until Ctrl+C), `--silence-timeout` seconds (0 = off), `--cert-sha256` fingerprint, `--no-udp` and `--udp-version 1|2|3` (see below), `--h264` and `--gpu-decode` (experimental, see below), `--metrics` path for a JSON summary written on exit (connects, reconnect attempts, outages, round-trip time, bytes in and out), `--log-graphics` to log the graphics pipeline at debug level (including the codecs the client advertises and the server confirms, such as `avc420=true avc444=true`; all other logging stays at info).

UDP: RDP's UDP side channel (reliable mode only) is used when the server offers it; `--no-udp` keeps the session on TCP alone (`--udp` is still accepted and changes nothing). The UDP setup runs alongside the connection and the session, so it never delays connecting: when the server does not answer, the session simply stays on TCP and one warning is logged after about 10 s. When it succeeds, the server moves graphics to UDP. Version 2 is offered unless `--udp-version` says otherwise; it is the only version the test host answered (`docs/superpowers/plans/2026-12-10-transport-resilience.md`, task 5).

H.264: `--h264` advertises the graphics capability sets mstsc advertises, so a Windows host sends H.264 (AVC444) for the whole screen; without it the host sends ClearCodec and RemoteFX Progressive. H.264 needs about a sixth of the bandwidth and more CPU per frame. In the headless client H.264 is off by default and decoded on the CPU; `--gpu-decode` there decodes on the GPU and copies the picture back, which is slower than CPU decode for desktop content (both experimental). The window takes the fast path by default (see "Display path" below). `--dump-frames DIR` with `--dump-at SECONDS` writes the picture being shown to PNG and exits, for comparing modes. `--smooth-coarse` (window only, not with `--no-gpu-compose`; experimental) smooths areas the host has sent only in coarse quality until the final picture arrives; `--smooth-threshold N` (default 36) sets how much a colour channel may vary and still be averaged, and `--smooth-debug` tints the areas it acts on. It removes blocks in video at the cost of fine texture and does not hide the blocks H.264 shows in flat dark areas while scrolling; those are absent without H.264 (`--no-h264` in the window). `--remote-keys SCRIPT` sends a scripted sequence of keys and mouse steps to the remote session after connecting, for unattended measurements (steps separated by `;`: `wait:SECONDS`, `key:ctrl+t`, `text:...`, `move:X,Y`, `click`, `wheel:N`). With `--log-graphics`, a `Quant quality` line reports once a second the QP and quality values of the H.264 rectangles the host sent. `--log-graphics` prints, per graphics frame, the codecs used and the decode, conversion and total time, and once a second what the session applied and the window uploaded and presented. A Windows host sends about 30 frames per second unless `DWMFRAMEINTERVAL` (DWORD, 15) is set under `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations` on it. Numbers: `docs/superpowers/plans/2026-12-10-hardware-decode.md`.

Liveness: the session socket has TCP keepalive (first probe after 5 s without traffic, dropped after 5 unanswered probes) and drops when sent data stays unacknowledged for 15 s, so the operating system ends a dead connection within about 15 s. After a drop, the next attempt starts as soon as the route to the server is back. Input keepalive is sent every 10 s so that a dead TCP link fails on write, and a connection attempt that produces no event for 15 s is abandoned. `--silence-timeout <seconds>` (0 = off, the default) additionally treats an established session as lost when the server sends nothing at all for that long. It is off by default because an idle remote desktop sends nothing, and at the pinned IronRDP commit there is no client request that makes a healthy server answer (no Refresh Rect or Suppress Output input, no client-initiated echo), so a quiet-but-healthy session cannot be told from a silently dead link. Turn it on (for example `--silence-timeout 60`) only if keepalive does not catch a dead link on your network, and accept that a session with a static desktop is then reconnected after that time.

Security options (both off by default; each logs a warning when used):

- By default the server certificate is validated (chain and server name) and only NLA (CredSSP) security is offered, so a man-in-the-middle cannot capture the password. Connect by the name in the server's certificate. The TLS backend is rustls; trust roots come from the Windows certificate store through `rustls-native-certs`, which reads only the current user's `Root` store (`Cert:\CurrentUser\Root`) and skips expired roots and roots not valid for server authentication. It does not use the bundled webpki roots, and it does not read the `CA` (intermediate) store, so a server must send its intermediates. A certificate imported into `Cert:\CurrentUser\Root` is therefore trusted; one placed only in `LocalMachine\Root` is trusted only if Windows shows it in the current user's merged `Root` view.
- Self-signed servers: pin the certificate with `--cert-sha256 <64 hex digits>` (case-insensitive; colons or spaces allowed), the SHA-256 over the certificate's DER bytes. A certificate with that fingerprint is accepted even though it is untrusted; any other untrusted certificate is rejected and not retried (exit code 3). Prefer this over `--insecure-accept-any-certificate`: it trusts one exact certificate and keeps the password safe from a man-in-the-middle. To find the fingerprint, connect once without the flag: the rejected certificate's fingerprint is logged at warn level (`sha256=...`); verify it out of band (for example `Get-FileHash -Algorithm SHA256` of the exported `.cer`, or `certutil -hashfile server.cer SHA256`) before copying it into `--cert-sha256`. The pin is an exception to normal validation, not a restriction: a certificate that the Windows store already trusts is accepted whether or not it matches the pin (IronRDP consults the pin only after strict validation fails). The flag cannot be combined with `--insecure-accept-any-certificate`. Importing the certificate into `Cert:\CurrentUser\Root` and connecting by a name in the certificate also works.
- `--insecure-accept-any-certificate` skips certificate validation (needed for servers with self-signed certificates). The password can then be stolen by anyone on the network path.
- `--allow-tls-only` also offers plain TLS security without NLA, for servers that do not support NLA. The password is then sent in the graphical login after the TLS handshake.

Shutdown: Ctrl+C (or `--duration` expiring) asks the session to close and waits at most 5 s for the server to acknowledge. A second Ctrl+C does not force-quit; the process exits on its own after that bound.

## Windowed client

```powershell
cargo run --release -p rmstsc-gui
```

Without arguments it opens the connection dialog (computer, user name, password, display size, scaling). The password is typed there, held only in memory, and saved only if "Remember password" is ticked, then only in Windows Credential Manager and only after a successful login. `cargo run --release -p rmstsc-gui -- <host> --user <name>` skips the dialog when a saved password exists or `RMSTSC_PASSWORD` is set.

Options: `--port`, `--domain`, `--width` and `--height` (1280 x 800), `--fullscreen` (the session gets the monitor's resolution), `--scale native|fit|stretch` (native 1:1 with scrollbars is the default, as in mstsc), `--cert-sha256`, `--insecure-accept-any-certificate`, `--allow-tls-only`, `--no-sound`, `--no-clipboard`, `--no-udp`, `--no-h264`, `--no-gpu-compose`, `--no-gpu-decode`, `--dump-frames`, `--dump-at`, `--smooth-coarse`, `--smooth-threshold`, `--smooth-debug`, `--remote-keys`, `--debug-lose-device-at`, `--log-graphics`. Exit codes are the same as below.

`rmstsc-gui` is a GUI-subsystem program on Windows: a double click opens no console window, and started from a terminal it attaches to that terminal's console for its output. PowerShell and cmd therefore do not wait for it, its output can appear after the prompt has returned, and in PowerShell `$LASTEXITCODE` is empty after `& rmstsc-gui`. To wait for it and get its exit code, use `(Start-Process rmstsc-gui -ArgumentList '<host>','--user','<name>' -Wait -PassThru).ExitCode` (PowerShell) or `start /wait rmstsc-gui ...` (cmd).

Display path: with no options the window takes the fastest path, as mstsc does. It asks the server for H.264, composes the remote desktop on the GPU (colour conversion and the AVC444 merge in shaders, on any backend), and on Windows decodes H.264 on the GPU with the pictures staying there (the window then draws with DirectX 12). Each piece falls back on its own and never ends the session:

- the GPU compositor cannot be created at start-up: the desktop is composed on the CPU and uploaded, with H.264 decoded on the CPU (one warning);
- GPU decode cannot work (another OS, a backend other than DirectX 12, no NV12 textures, the decoder's shared textures cannot be opened): H.264 is decoded on the CPU and still composed on the GPU;
- the GPU decoder's pictures cannot be used during a session: one warning, and the connection is resumed with the reconnect cookie with H.264 decoded on the CPU from then on (the card reads "The video decoder failed"). This resume does not count as a reconnect attempt, and a login that fails on it is never retried;
- a graphics device lost three times within a minute steps down: first CPU decode, then the software adapter, then exit with an error (`crates/rmstsc-gui/src/display.rs`).

The negative flags turn pieces off: `--no-h264` (ClearCodec and RemoteFX Progressive instead; every graphics capability set then says AVC is disabled, so no server sends H.264), `--no-gpu-compose` (compose on the CPU; implies `--no-gpu-decode`) and `--no-gpu-decode` (decode H.264 on the CPU, compose on the GPU). `--h264`, `--gpu-compose` and `--gpu-decode` are still accepted and change nothing. Every connection logs one `display path` line at info level with the codec request, the composition and the decode, and for anything not on the GPU, why. On the Snapdragon laptop the Adreno's decoder decoded one of four synthetic test streams wrongly; against the test host its pictures were identical to CPU decode (`docs/superpowers/plans/2026-12-10-hardware-decode.md`, task 4), so GPU decode stays on there; `--no-gpu-decode` turns it off.

Certificates in the window: when the server's certificate is not trusted by the system (and neither `--cert-sha256` nor `--insecure-accept-any-certificate` is given), the window shows the certificate (issued to, issued by, validity, SHA-256 fingerprint) and asks whether to connect. Nothing but the TLS handshake has reached the server at that point, so the password is not sent before the user decides. "Connect" trusts exactly that certificate for this run (reconnects do not ask again); with "Don't ask again for this computer" its fingerprint is also stored in Windows Credential Manager as `rmstsc-cert:<host>:<port>` (host in lower case; a generic credential, which Credential Manager lists with the account prefix as `sha256.rmstsc-cert:<host>:<port>`), and later connections accept it without asking. A computer that later presents a different certificate is asked about again, showing the previous and the new fingerprint. To forget a remembered certificate, remove that entry under Windows Credentials. "Cancel" returns to the connection dialog. The command-line client never asks: there a rejected certificate's fingerprint is logged with the hint to pass `--cert-sha256`.

- The session's resolution is fixed at connect, as in mstsc. Ctrl+Alt+S switches smart sizing, Ctrl+Alt+Enter full screen; maximising the session window (title-bar button, double click, Win+Up) also goes to full screen, and leaving it returns the earlier window.
- In full screen a toolbar appears at the top edge (pin, connection info, smart sizing, minimise, leave full screen, disconnect), and the Windows key, Alt+Tab, Alt+Esc, Alt+Space, Alt+F4 and Ctrl+Esc go to the remote computer. In a normal window they act locally. Ctrl+Alt+Del cannot be captured by any program.
- The toolbar's connection info shows the network (state, transport, round-trip time and traffic of the TCP connection), the display and the session. Transport reads "TCP, UDP offered" when UDP is on: IronRDP does not tell the client whether the UDP channel came up, so round-trip time and traffic always describe TCP alone. The display rows include what the last 30 graphics frames used: the codec (`H.264 (AVC444v2)`, `RemoteFX Progressive + ClearCodec`, `Bitmaps (no graphics pipeline)`), where H.264 is decoded and the desktop composed (GPU, or CPU with the reason), the graphics adapter and backend, and the average decode time and H.264 size per frame ("—" without H.264). With `--no-gpu-compose` the client sees only the decoder's pictures: the codec reads just "H.264", and times and sizes are per picture.
- The clipboard (text, images, files) is shared and the session's audio plays locally. As in mstsc, something copied locally while the session window is active is not offered to the remote side; copy it in the other program first, then switch.
- When the connection drops, a card shows the reconnect countdown with "Try now" and "Disconnect"; the picture stays, dimmed.
- Windows is the verified platform ([docs/verification.md](verification.md)). On Linux the client builds and its tests run in CI, but saved passwords, clipboard, system keys and the Windows look are not implemented there yet.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Closed by the user (Ctrl+C) or `--duration` reached |
| 1 | Engine construction or runtime error (invalid configuration, cannot start the runtime); the message is printed to stderr |
| 2 | Authentication failed (not retried) |
| 3 | Protocol negotiation failed, certificate rejected, or the server rejected the login without a clear authentication error (not retried before a first successful connection) |
| 4 | Server ended the session deliberately (logoff, administrative disconnect, replaced by another connection, idle or session timeout, access or licensing denial, or a reason the client does not recognise). Recoverable server-side errors (out of memory, a crashed session component, server shutdown or reboot, RDP protocol errors) are retried like a lost link |
| 5 | Reconnect attempts exhausted or outage too long |
| 64 | `RMSTSC_PASSWORD` is not set |

## Manual check against a real Windows host

1. Start a session with `--metrics metrics.json` and no `--duration`.
2. Disable the host's network adapter (or yours) for about 75 seconds, then re-enable it. A shorter drop usually does not break the TCP connection when the address stays the same, so the session rides through it without a reconnect (see [docs/verification.md](verification.md)).
3. Confirm the log shows `reconnecting` followed by `connected`.
4. Press Ctrl+C and confirm `metrics.json` has exactly one entry in `outages_ms`.
