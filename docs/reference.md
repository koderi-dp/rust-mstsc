# Reference

Build prerequisites, every option of both clients and of the server, certificate handling, exit
codes and the manual check against a real host. The short version is in the [README](../README.md).

## Prerequisites

- Rust 1.100.1, installed automatically through `rust-toolchain.toml` (rustup).
- Both Windows targets for that toolchain, because `just check` checks both: `rustup target add aarch64-pc-windows-msvc x86_64-pc-windows-msvc` (run inside the project; the host's own target is already there).
- LLVM with `clang-cl` on PATH, needed because the rustls crypto provider (`aws-lc-sys`) is built from C for ARM64: `winget install LLVM.LLVM` (installs the native build on ARM64; add `C:\Program Files\LLVM\bin` to PATH), `scoop install llvm` (then add `%USERPROFILE%\scoop\apps\llvm\current\bin` to PATH), or the Visual Studio "C++ Clang Compiler for Windows" component. `just check` stops early with a message if `clang-cl` is missing.
- [`just`](https://github.com/casey/just) and a shell for it (Git Bash). On Windows the justfile runs `C:/Program Files/Git/bin/bash.exe` by full path, not `bash` from PATH, because on a machine with WSL that name resolves to the Linux shell. If Git is installed elsewhere, pass its bash: `just --shell <path-to-bash.exe> --shell-arg -cu check`.

On Linux (tested on Ubuntu 24.04, including WSL):

- `sudo apt install build-essential pkg-config clang cmake git rustup libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev libxcursor-dev libxrandr-dev libxi-dev libasound2-dev libvulkan-dev mesa-vulkan-drivers vulkan-tools libva-dev vainfo mesa-utils` (the windowing, audio, Vulkan and VA-API packages are for the windowed client and hardware decode, plans 2 and 3).
- `rustup default 1.100.1` (`rust-toolchain.toml` selects it inside the project).
- `just` 1.59 or newer: `cargo install just --locked`. Ubuntu's packaged `just` is too old for this justfile.
- In WSL, work in a clone on the Linux filesystem, not under `/mnt/c`, and put `~/.cargo/bin` before the Windows `cargo.exe` on PATH. WSLg has no GPU acceleration on the Snapdragon laptop (`llvmpipe`).

## Build

```powershell
just check   # Windows: cargo check on x64 and ARM64, plus clippy; Linux/macOS: check and clippy for the host
just test    # unit and supervisor tests (all crates)
just e2e     # end-to-end tests: client reconnect and input against the chaos proxy, and the server with our client (run on the host architecture)
```

## Run

The password is read only from the `RMSTSC_PASSWORD` environment variable. It is never a command-line option. The client keeps its own copy zeroed on drop, but the variable stays in the process environment (removing it needs `unsafe` in edition 2024, which the workspace forbids) and IronRDP keeps a copy in its configuration for the life of the session.

```powershell
$env:RMSTSC_PASSWORD = '<password>'
cargo run -p rmstsc -- <host> --user <name> --duration 60 --metrics metrics.json
```

Options: `--port` (3389), `--domain`, `--width` (1280), `--height` (720), `--duration` seconds (0 = until Ctrl+C), `--silence-timeout` seconds (0 = off), `--cert-sha256` fingerprint, `--no-udp` and `--udp-version 1|2|3` (see below), `--h264` and `--gpu-decode` (experimental, see below), `--metrics` path for a JSON summary written on exit (connects, reconnect attempts, outages, round-trip time, bytes in and out, `stop_reason`; when the server ended the session, also `server_end_reason` and `server_end_message`, see exit code 4), `--log-graphics` to log the graphics pipeline at debug level (including the codecs the client advertises and the server confirms, such as `avc420=true avc444=true`; all other logging stays at info).

UDP: RDP's UDP side channel (reliable mode only) is used when the server offers it; `--no-udp` keeps the session on TCP alone (`--udp` is still accepted and changes nothing). The UDP setup runs alongside the connection and the session, so it never delays connecting: when the server does not answer, the session simply stays on TCP and one warning is logged after about 10 s. When it succeeds, the server moves graphics to UDP. Version 2 is offered unless `--udp-version` says otherwise; it is the only version the test host answered (`docs/measurements.md`, Plan 4).

H.264: `--h264` advertises the graphics capability sets mstsc advertises, so a Windows host sends H.264 (AVC444) for the whole screen; without it the host sends ClearCodec and RemoteFX Progressive. H.264 needs about a sixth of the bandwidth and more CPU per frame. In the headless client H.264 is off by default and decoded on the CPU; `--gpu-decode` there decodes on the GPU and copies the picture back, which is slower than CPU decode for desktop content (both experimental). The window takes the fast path by default (see "Display path" below). `--dump-frames DIR` with `--dump-at SECONDS` writes the picture being shown to PNG and exits, for comparing modes. `--smooth-coarse` (window only, not with `--no-gpu-compose`; experimental) smooths areas the host has sent only in coarse quality until the final picture arrives; `--smooth-threshold N` (default 36) sets how much a colour channel may vary and still be averaged, and `--smooth-debug` tints the areas it acts on. It removes blocks in video at the cost of fine texture and does not hide the blocks H.264 shows in flat dark areas while scrolling; those are absent without H.264 (`--no-h264` in the window). `--remote-keys SCRIPT` sends a scripted sequence of keys and mouse steps to the remote session after connecting, for unattended measurements (steps separated by `;`: `wait:SECONDS`, `key:ctrl+t`, `text:...`, `move:X,Y`, `click`, `wheel:N`). With `--log-graphics`, a `Quant quality` line reports once a second the QP and quality values of the H.264 rectangles the host sent. `--log-graphics` prints, per graphics frame, the codecs used and the decode, conversion and total time, and once a second what the session applied and the window uploaded and presented. A Windows host sends about 30 frames per second unless `DWMFRAMEINTERVAL` (DWORD, 15) is set under `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations` on it. Numbers: `docs/measurements.md`.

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

Without arguments it opens the connection dialog (computer, user name, password, display size, scaling). The password is typed there, held only in memory, and saved only if "Remember password" is ticked, then only in Windows Credential Manager (on macOS the login keychain) and only after a successful login. `cargo run --release -p rmstsc-gui -- <host> --user <name>` skips the dialog when a saved password exists or `RMSTSC_PASSWORD` is set.

Options: `--port`, `--domain`, `--width` and `--height` (1280 x 800), `--fullscreen` (the session gets the monitor's resolution), `--scale native|fit|stretch` (native 1:1 with scrollbars is the default, as in mstsc), `--cert-sha256`, `--insecure-accept-any-certificate`, `--allow-tls-only`, `--no-sound`, `--no-clipboard`, `--no-udp`, `--no-h264`, `--no-gpu-compose`, `--no-gpu-decode`, `--dump-frames`, `--dump-at`, `--smooth-coarse`, `--smooth-threshold`, `--smooth-debug`, `--remote-keys`, `--debug-lose-device-at`, `--log-graphics`, `--log-info-panel` (diagnostic: logs the connection-info panel's rows every 5 s while connected, at info level; they hold sizes, rates and the certificate's mode, nothing secret). Exit codes are the same as below.

`rmstsc-gui` is a GUI-subsystem program on Windows: a double click opens no console window, and started from a terminal it attaches to that terminal's console for its output. PowerShell and cmd therefore do not wait for it, its output can appear after the prompt has returned, and in PowerShell `$LASTEXITCODE` is empty after `& rmstsc-gui`. To wait for it and get its exit code, use `(Start-Process rmstsc-gui -ArgumentList '<host>','--user','<name>' -Wait -PassThru).ExitCode` (PowerShell) or `start /wait rmstsc-gui ...` (cmd).

Display path: with no options the window takes the fastest path, as mstsc does. It asks the server for H.264, composes the remote desktop on the GPU (colour conversion and the AVC444 merge in shaders, on any backend), and on Windows decodes H.264 on the GPU with the pictures staying there (the window then draws with DirectX 12). Each piece falls back on its own and never ends the session:

- the GPU compositor cannot be created at start-up: the desktop is composed on the CPU and uploaded, with H.264 decoded on the CPU (one warning);
- GPU decode cannot work (another OS, a backend other than DirectX 12, no NV12 textures, the decoder's shared textures cannot be opened): H.264 is decoded on the CPU and still composed on the GPU;
- the GPU decoder's pictures cannot be used during a session: one warning, and the connection is resumed with the reconnect cookie with H.264 decoded on the CPU from then on (the card reads "The video decoder failed"). This resume does not count as a reconnect attempt, and a login that fails on it is never retried;
- a graphics device lost three times within a minute steps down: first CPU decode, then the software adapter, then exit with an error (`crates/rmstsc-gui/src/display.rs`).

The negative flags turn pieces off: `--no-h264` (ClearCodec and RemoteFX Progressive instead; every graphics capability set then says AVC is disabled, so no server sends H.264), `--no-gpu-compose` (compose on the CPU; implies `--no-gpu-decode`) and `--no-gpu-decode` (decode H.264 on the CPU, compose on the GPU). `--h264`, `--gpu-compose` and `--gpu-decode` are still accepted and change nothing. Every connection logs one `display path` line at info level with the codec request, the composition and the decode, and for anything not on the GPU, why. On the Snapdragon laptop the Adreno's decoder decoded one of four synthetic test streams wrongly; against the test host its pictures were identical to CPU decode (`docs/measurements.md`, Plan 3), so GPU decode stays on there; `--no-gpu-decode` turns it off.

Certificates in the window: when the server's certificate is not trusted by the system (and neither `--cert-sha256` nor `--insecure-accept-any-certificate` is given), the window shows the certificate (issued to, issued by, validity, SHA-256 fingerprint) and asks whether to connect. Nothing but the TLS handshake has reached the server at that point, so the password is not sent before the user decides. "Connect" trusts exactly that certificate for this run (reconnects do not ask again); with "Don't ask again for this computer" its fingerprint is also stored in Windows Credential Manager as `rmstsc-cert:<host>:<port>` (host in lower case; a generic credential, which Credential Manager lists with the account prefix as `sha256.rmstsc-cert:<host>:<port>`), and later connections accept it without asking. A computer that later presents a different certificate is asked about again, showing the previous and the new fingerprint. To forget a remembered certificate, remove that entry under Windows Credentials. "Cancel" returns to the connection dialog. The command-line client never asks: there a rejected certificate's fingerprint is logged with the hint to pass `--cert-sha256`.

- The session's resolution is fixed at connect, as in mstsc. Ctrl+Alt+S switches smart sizing, Ctrl+Alt+Enter full screen; maximising the session window (title-bar button, double click, Win+Up) also goes to full screen, and leaving it returns the earlier window.
- In full screen a toolbar appears at the top edge (pin, connection info, smart sizing, minimise, leave full screen, disconnect), and the Windows key, Alt+Tab, Alt+Esc, Alt+Space, Alt+F4 and Ctrl+Esc go to the remote computer. In a normal window they act locally. Ctrl+Alt+Del cannot be captured by any program.
- The toolbar's connection info shows the network (state, transport, round trips, traffic of the TCP connection), the display and the session. Transport says what the UDP side channel does, as IronRDP reports it: `TCP` (UDP off, or the server offers none), `TCP (UDP being set up)`, `TCP (UDP up, not used yet)`, `TCP + UDP (traffic rows: TCP only)` once the graphics travel over UDP, `TCP (UDP failed: <reason>)` (for example `handshake-timeout`) or `TCP (UDP closed)`. The traffic rows always describe the TCP connection alone.
- Round trips, in tenths of a millisecond below 10 ms. `Round trip, UDP` (only while a UDP tunnel is up) is the UDP transport's own smoothed estimate (RFC 6298; its samples come from the handshake and from acknowledgements of what the client sends over UDP, delayed acknowledgements left out), with its lowest sample and the number of samples: `4.2 ms (lowest 3.1 ms, 57 samples)`. Few samples mean the smoothed value is old. `Round trip, TCP` is the OS's view of the session socket (Windows `SIO_TCP_INFO`, Linux `TCP_INFO`): the lowest round trip measured on the connection first, then the smoothed estimate, which on a link with little traffic mostly measures the peer's delayed acknowledgements: `2.1 ms lowest (smoothed 48 ms)` on an idle LAN. Judge the network's latency by the lowest values and by the UDP row while the graphics go over UDP.
- Resolution is the session's desktop as it arrives (it follows the server's size changes). The scale factor is shown only where the server gave the session the size the client asked for, since RDP does not confirm the scale factor: against a Windows host `1280 × 800 at 175%`; against a server that keeps its own display's size, as `rmstsc-server` does, `2560 × 1600 (the server's size)`. The display rows include what the last 30 graphics frames used: the codec (`H.264 (AVC444v2)`, `RemoteFX Progressive + ClearCodec`, `Bitmaps (no graphics pipeline)`), where H.264 is decoded and the desktop composed (GPU, or CPU with the reason), the graphics adapter and backend, and the average decode time and H.264 size per frame ("—" without H.264). With `--no-gpu-compose` the client sees only the decoder's pictures: the codec reads just "H.264", and times and sizes are per picture.
- The clipboard (text, images, files) is shared and the session's audio plays locally. As in mstsc, something copied locally while the session window is active is not offered to the remote side; copy it in the other program first, then switch. Files go both ways, folders included, as in mstsc: copied files are pasted in Explorer (or any program that pastes `FileContents` streams); the remote side reads them only when the paste asks. A paste started by a script inside its own process (for example `Shell.Application`'s `Paste` verb from PowerShell) gets the file list but never the contents; open an Explorer window and paste there. File names and contents are never logged.
- When the connection drops, a card shows the reconnect countdown with "Try now" and "Disconnect"; the picture stays, dimmed.
- Windows is the verified platform ([docs/verification.md](verification.md)). On Linux the client builds and its tests run in CI, but saved passwords, clipboard, system keys and the Windows look are not implemented there yet.
- On macOS `just app` makes `target/release/rmstsc.app`. Passwords are kept in the login keychain, trusted certificates and the last computer (with its display and scaling choice) in `~/Library/Application Support/rmstsc`, and the log of a client started from the Finder in `~/Library/Logs/rmstsc.log`. In full screen Cmd combinations and Ctrl with the arrows or Space go to the session once the user allows rmstsc under Privacy & Security > Accessibility; Cmd+Option+Esc and Ctrl+Cmd+Q stay local, and Ctrl+Option+Enter leaves full screen. Option is the remote Alt key, so Option+Tab is Alt+Tab there and needs no permission. Minimise in the full-screen toolbar hides the program, since macOS cannot minimise a full-screen window; its Dock icon brings it back. `just app` signs with the "Developer ID Application" certificate in the keychain, or the one `RMSTSC_SIGN_IDENTITY` names, and macOS keeps these permissions from build to build; without one the app is signed ad hoc and macOS asks again after each build.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Closed by the user (Ctrl+C) or `--duration` reached |
| 1 | Engine construction or runtime error (invalid configuration, cannot start the runtime); the message is printed to stderr |
| 2 | Authentication failed (not retried) |
| 3 | Protocol negotiation failed, certificate rejected, or the server rejected the login without a clear authentication error (not retried before a first successful connection) |
| 4 | Server ended the session deliberately (logoff, administrative disconnect, replaced by another connection, idle or session timeout, access or licensing denial, or a reason the client does not recognise). The window's dialog and the command-line client's last log line say which in one sentence; the metrics name it in `server_end_reason` (`LoggedOff`, `Disconnected`, `Replaced`, `LogonRefused`, `TimedOut`, `Other`) and `server_end_message` (for `Other` with the server's code, when it sent one). Recoverable server-side errors (out of memory, a crashed session component, server shutdown or reboot, RDP protocol errors) are retried like a lost link |
| 5 | Reconnect attempts exhausted or outage too long |
| 64 | `RMSTSC_PASSWORD` is not set |

## Server

`rmstsc-server` (plan 5, `docs/architecture.md`) shares the desktop of the Windows session it runs in over RDP. Our client and mstsc connect to it, see the primary display, type and click, share the clipboard and hear the machine's sound. It is Windows only: its core names no OS types and reaches capture, input, the account check, display power, the encoder, clipboard and sound through interfaces that only `rmstsc-platform` implements, for Windows. On other systems it builds and its tests run, but it cannot share a screen.

What it is not: it does not replace Windows' own Remote Desktop service (that is plan 6). It is an ordinary program inside a logged-on session, so:

- it cannot show the logon screen, the lock screen, a UAC prompt or Ctrl+Alt+Del (the secure desktop), and cannot start a session for a user who is not logged on;
- it must run in the user's interactive desktop session. Started from SSH, as a service or in session 0 it does not start ("this program does not run in an interactive session"). On the test machine, started inside a Remote Desktop session it exited with code 1; the cause was not looked at. See "Running it on the test machine" below;
- it serves one session at a time. A client that logs on while a session is live takes it over; since only one account can log on, that is the same user coming back, typically after a dropped link the old session has not noticed yet.

Build (prerequisites as above; ARM64 needs `clang-cl`). H.264 on the CPU uses OpenH264, built from its bundled sources with the MSVC C++ compiler and without assembly (no NASM needed):

```powershell
cargo build --release -p rmstsc-server                                  # host architecture: target\release\rmstsc-server.exe
cargo build --release -p rmstsc-server --target x86_64-pc-windows-msvc   # x64, also from an ARM64 machine
cargo build --release -p rmstsc-server --target aarch64-pc-windows-msvc  # ARM64
```

Start it in the desktop session to be shared, from a terminal there: `rmstsc-server.exe`. It runs until Ctrl+C. There is no option that takes a password and no general log-level option. Options (all off unless a default is given):

- `--address <IP>`: address to listen on; repeat for several. Default: all IPv4 and all IPv6 addresses (an IPv6 listener takes IPv6 clients only, so IPv4 has its own).
- `--port <PORT>` (3390): 3389 belongs to Windows' own Remote Desktop service. The UDP side channel uses the same port number.
- `--allow-any-address`: accept clients from any address. By default only loopback, private (10/8, 172.16/12, 192.168/16), link-local and IPv6 unique-local and link-local addresses may connect; any other connection is closed before anything is read from it.
- `--data-dir <DIR>` (`%LOCALAPPDATA%\rmstsc-server`): where the certificate is kept.
- `--test-pattern`: a moving test pattern instead of the screen; input is counted, not injected, and the clipboard and sound are not shared. `--width` (1280) and `--height` (720) set its size, 200 to 8192 each, and need `--test-pattern`.
- `--no-h264`: every client gets bitmap updates; the graphics pipeline is not offered (for diagnosis).
- `--no-gpu-encode`: encode H.264 with OpenH264 on the CPU instead of the GPU's encoder (for diagnosis).
- `--no-clipboard`: do not share the clipboard.
- `--no-sound`: do not send what the machine plays.
- `--no-udp`: do not offer the UDP side channel; everything goes over TCP.

At start it prints: the certificate's path and whether it was made now or kept from an earlier run; its SHA-256 fingerprint, to compare with what the client shows; each listening address; whether UDP is offered and on which port; that a client that stops answering is noticed within about 15 s and a dropped client resumes with the reconnect cookie; which client addresses may connect; the one Windows account that can log on; whether the screen or the test pattern is shared; H.264 off or on the CPU when so chosen; whether the clipboard and sound are shared. If the screen cannot be captured at that moment (the display asleep, the lock screen), one more line says why, and the server keeps running. When it cannot start at all it prints the reason and exits with code 1. Its log (info level) also names the H.264 encoder in use, each session's start (and whether it resumed with the cookie) and end, failed logons (without names, passwords or reasons) and whether each client gets H.264 or bitmaps.

Certificate: on the first run it makes a self-signed certificate (RSA 2048, for the computer's name and `localhost`, subject `rmstsc-server`) and keeps it as `server-cert.pem` and `server-key.pem` in the data directory, so a client that accepted it once keeps recognising it. The fingerprint is printed as 64 lower-case hex digits, the SHA-256 over the certificate's DER bytes: the same value the window's certificate prompt shows and `--cert-sha256` takes. Check it against the prompt before clicking "Connect" (with "Don't ask again for this computer" the window remembers it, see "Certificates in the window" above); for the headless client pass it: `rmstsc <host> --port 3390 --user <name> --cert-sha256 <fingerprint>`. Deleting the two files makes a new certificate on the next start, which clients then ask about again.

Firewall (the user adds these; elevated PowerShell, for port 3390):

```powershell
New-NetFirewallRule -DisplayName 'rmstsc-server (TCP)' -Direction Inbound -Protocol TCP -LocalPort 3390 -Action Allow
New-NetFirewallRule -DisplayName 'rmstsc-server (UDP)' -Direction Inbound -Protocol UDP -LocalPort 3390 -Action Allow   # optional
```

TCP is required. UDP carries the graphics to clients that ask for it; without the rule the session stays on TCP (tested on loopback by dropping UDP; with the real firewall rule missing, not yet checked by hand).

Who can log on: only the Windows account the server runs as, with its Windows password, over NLA (CredSSP inside TLS); there is no mode without authentication and encryption. Windows checks the password (Negotiate, as for its own Remote Desktop) and the server then compares the account's security identifier with its own, so another account with a valid password is refused. Failed logons are slowed down per source address: every connection counts as failed until a logon from that address succeeds; the first three cost nothing (a client closing its first connection to ask about the certificate counts as one), then the next one waits 1 s, doubling up to 60 s; an address starts afresh after 15 min without attempts. A connection that must wait is held, not refused, so a real user on a flaky network is slowed down, not locked out. A wrong password is refused and our client does not retry it.

What is shared:

- The screen: the primary display, captured with DXGI Desktop Duplication. To a client whose graphics pipeline takes AVC420 (ours, and mstsc) it goes as H.264 (AVC420), encoded on the capture's GPU with Media Foundation without leaving the GPU: the hardware encoder on that adapter, else Microsoft's software encoder, else OpenH264 on the CPU. At most 3 frames wait for the client's acknowledgement; while the window is full nothing is encoded and the newest picture wins. Areas that stop changing are sent again sharp (64-pixel tiles, still for 300 ms). A client without AVC420, a desktop larger than 3840 x 2160, or `--no-h264` gets bitmap updates of the changed areas. The pointer goes as pointer updates, not in the picture.
- Input: keys by scancode (with the extended flag), Unicode characters, absolute mouse moves, five buttons and both wheels, and the client's Caps, Num and Scroll Lock state. Keys and buttons still held when a client leaves are released. Nothing logs what was typed or where the pointer went. Injected input goes to whatever window is in front, as a real keyboard's would.
- The clipboard: text, images and files (folders included), both ways, from the moment the client's clipboard channel is up until the session ends; a client that takes over gets its own, and nothing the first session still sends reaches it. A client's files are pasted on this machine as in an mstsc session: Explorer reads them only when the paste asks (see the client's note above on scripted pastes). File names and contents are never logged.
- Sound: what the default output device plays (WASAPI loopback), as 16-bit PCM (48 kHz stereo offered first, then 44.1 and 22.05 kHz stereo and mono), only while a client that asked for audio is connected. Silence is not sent. The default device is checked every 500 ms and a change reopens the capture; a removed device is retried every second. About 10 to 11 ms from the sound engine to the connection on the Snapdragon laptop, plus the client's playback buffer.

Display asleep or locked: a display that is asleep, the lock screen, a UAC prompt or Ctrl+Alt+Del all make Windows refuse duplication with "access denied". The server does not stop for it: it says why in one line (what it could find out: the console display's state, whether another desktop takes the input) and each session tries again every second. While a client is connected the server asks Windows to keep the display and system on; at a session's start it wakes a display that is off with a one-pixel pointer move and back, and repeats that every 10 s while capture fails. Over the lock screen or a UAC prompt the client keeps the last picture and its input is refused until the normal desktop returns. Still fatal at start: no display, not an interactive session, a rotated display, OS errors the server cannot explain.

Display changes: the session always has the display's resolution; the client's window size is not followed (no Display Control is offered) and the client scales. A mode change made on the server machine is followed: the client is reactivated at the new size with a new capture, surface and encoder and a key frame.

Reconnect and dead clients: the reconnect cookie is on, so a client whose link dropped resumes the session without the password (the cookie stays inside IronRDP, never logged). After a server restart the cookie is refused and our client logs on once with the password it holds; if that fails it stops and does not retry. Every accepted socket gets the client's liveness settings: TCP keepalive after 5 s idle, 5 probes 1 s apart, and 15 s at most for unacknowledged data. A write that makes no progress for 15 s ends the connection, and no frame acknowledged for 15 s while the window is full ends the session (this also covers graphics lost on UDP; the client then resumes on TCP). A session's capture, display request, clipboard and sound end with it. Not detected: a stuck client while the screen is still (no frame goes missing), and a client that reads but does nothing else (an idle user looks the same). The RDP heartbeat is sent every 5 s of silence to clients that ask for it; it serves the client only.

Known limits (details and numbers in the plan's task notes):

- The secure desktop (lock screen, UAC prompt, Ctrl+Alt+Del) is neither shown nor usable; only plan 6 removes this. Injected input does not reach windows of programs with higher rights (elevated) either.
- The client's window size is not followed; the client scales. More than one monitor: only the primary display is shared (other monitors not checked).
- Pointer shapes larger than 384 x 384 are not sent (the limit of RDP's large pointer).
- Pause: IronRDP's server drops the keyboard event's `EXTENDED1` flag, with which mstsc sends Pause, so Pause arrives as the Ctrl key (from the code; not tried by hand). Our client does not send Pause at all.
- Gradual intra refresh is not used: all three encoders report it, but on Qualcomm every frame grew to key-frame size and on Intel every frame carried an intra stripe. Key frames go only at the start and on request.
- AVC444 is not implemented: thin coloured text loses its colour through AVC420 (measured), black text does not. Planned as a task of its own.
- The GPU path's colour is about one level off in chroma (an RGB channel up to about 2), measured on both GPUs.
- Rate control raises the motion quantiser on a full acknowledgement window, late acknowledgements, auto-detect's round trip over its lowest (probed every 250 ms during a session, on the TCP connection even while the graphics go over UDP) and the bytes sent against a bandwidth measured around one large write. Our client answers no bandwidth measurement on the UDP tunnel, so with the graphics on UDP rate control has no bandwidth. Not yet watched on a congested real link.
- OpenH264 is built from source, so it carries no patent licence from Cisco (that covers only Cisco's own binaries). It is the last fallback and the `--no-gpu-encode` encoder.
- A listening server is an attack surface the client never was; it has had no review of its own. Keep it on networks that are your own (the default address filter does).

Running it on the test host (which has no keyboard): log on to it with a Remote Desktop client through Windows' own Remote Desktop service, then, from a prompt inside that session (the test machine used the Administrator account), move the session to the physical console with `tscon <session id> /dest:console` (`query session` shows the id). The Remote Desktop client disconnects, and the session keeps running on the machine's display, unlocked: anyone at that display can use it. Start the server inside that session with a scheduled task set to run only when the user is logged on, started over SSH with `schtasks /run /tn <task name>`; a program started from SSH directly runs in session 0 and cannot capture the screen.

### The service: install, uninstall, recover (plan 6)

`just windows-sessions-package` builds that folder for x64 in `target/windows-sessions`: the program, the provider (`just provider`) and the display driver with its catalog, signed (`just driver`). The provider and the driver come from a clone of our IronRDP fork (`RMSTSC_IRONRDP_CLONE`, default `C:/source/projects/irdp-ph`), which must be clean and at the commit this workspace pins. The driver is signed with the code-signing certificate whose SHA-1 thumbprint is in `RMSTSC_DRIVER_CERT` (in your own certificate store); its public part is put beside the package as `rmstsc-driver.cer`. Needs the Windows Driver Kit (`winget install Microsoft.WindowsWDK.10.0.26100`) and the Windows SDK's `signtool`.

Run these from an elevated prompt. Put `rmstsc-server.exe` where only administrators can change it (for example under `C:\Program Files`), with `ironrdp_wtsprotocol_provider.dll` beside it and a `driver` folder holding `IronRdpIdd.inf`, `IronRdpIdd.dll` and `IronRdpIdd.cat`.

`rmstsc-server install` puts these on the machine:

- the data directory `%ProgramData%\rmstsc-server`, for SYSTEM and Administrators only;
- the service `rmstsc-server` (automatic start, LocalSystem, restarted on failure);
- with `--firewall`: inbound rules `rmstsc-server-TCP-In` and `rmstsc-server-UDP-In` for the service's port;
- with `--allow-ctrl-alt-del`: the policy `SoftwareSASGeneration`, its old value kept in `sas-policy-before.txt`.

By default the service serves Windows sessions, so install also adds what Windows' Remote Desktop service (TermService) needs. First it writes `windows-sessions-install.txt` to the data directory, naming what it is about to add; if that file cannot be written, nothing is changed. Then:

- the provider's COM class `HKLM\SOFTWARE\Classes\CLSID\{89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}`, pointing at the provider DLL where it is. Do not move or delete the DLL while installed;
- `C:\ProgramData\IronRDPDisplay` for the display driver, if it is not there yet (SYSTEM and Administrators full control, LOCAL SERVICE and NETWORK SERVICE read). An existing one is left as it is;
- the driver package, with `pnputil /add-driver IronRdpIdd.inf /install`. Its name in the driver store (`oemNN.inf`) goes into the record;
- the listener `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RMSTSC-Tcp`: a copy of Windows' `RDP-Tcp` with the provider's class, the service's port (3391) and the `Pd*` values cleared. It is written disabled and enabled as the very last value.

Install refuses, and changes nothing, if a file is missing, if `RMSTSC-Tcp` or the class exists already, if the driver package is in the store already, if the port is 3389 or another listener's, or if a record of an earlier install is still there. If a step fails, the steps before it are undone and the error says what was removed again. With the hidden `--dev-console-session` none of these parts are added.

Install does not restart TermService. It says that a restart is needed; the restart ends every Remote Desktop session on the machine. `--restart-termservice` does it, or `Restart-Service TermService -Force`.

`install --trust-driver-certificate` is for a driver signed with your own certificate. It adds `driver\rmstsc-driver.cer` (DER or PEM) to the machine's `Root` and `TrustedPublisher` stores before the driver package, so `pnputil` accepts the package. The machine then accepts any driver or program signed with that certificate's key. Only a certificate limited to code signing is accepted: it must list code signing as an extended key usage, and neither server authentication nor any usage, because a trusted root without that limit could pose as any website. The record names the certificate by its SHA-1 thumbprint and says, per store, whether it was there before. Without the flag no certificate is touched.

`rmstsc-server uninstall` removes the service, then what the record names, in reverse order: the listener (only while it still loads our provider), TermService restarted with `--restart-termservice`, the driver's devices and package, the certificate from the stores install added it to, `C:\ProgramData\IronRDPDisplay` if install made it, the class, and the record. Without `--restart-termservice`, TermService keeps the provider loaded until its next restart, and a driver package a session still uses cannot be removed. Such a failure is reported as a line, the rest goes on, and the record keeps what is left, so `uninstall` can be run again after the restart. Then it restores the Ctrl+Alt+Del policy; with `--firewall` it removes the rules; with `--remove-data` the certificate, the logs and then the data directory if empty.

`rmstsc-server recover` removes only the listener `RMSTSC-Tcp`, and only if it loads our provider. It needs neither the service nor the record. Run it first, over SSH, if remote logons stop working, then restart TermService (or pass `--restart-termservice`). `uninstall` still removes the rest afterwards.

## The own transport (plan 7)

Between our client and our server the whole RDP session can run inside one QUIC connection (TLS 1.3 over UDP). Off by default; it needs `--own-transport` on both sides.

- Flags, the same on `rmstsc`, `rmstsc-gui`, `rmstsc-server` and `rmstsc-server install`: `--own-transport`, `--no-own-transport` (the default for now), `--quic-port <PORT>` (default: the RDP port plus 1000, so 4390 for the standalone server and 4391 for the service).
- Firewall: inbound UDP on that port. `rmstsc-server install --firewall --own-transport` adds the rule `rmstsc-server-QUIC-In` and `uninstall --firewall` removes it. For the standalone server add it by hand, like the other two.
- The client waits 400 ms for QUIC (1.5 s for a server that answered it before), then connects by TCP and stays on TCP for that server for 5 minutes. The logon happens only after that choice.
- A silent connection is paused after 3 s and kept for 75 s; a paused connection never logs on. A longer drop ends in an ordinary reconnect.
- Metrics (`--metrics`): `transport` and `transports`, `round_trip_ms_min`, `round_trip_ms_last`, `bytes_in`, `bytes_out`, `lost_packets`, `pauses_ms`. In the window: the NETWORK rows of the info panel.
- Measuring it under delay and loss: `just loss` (about 45 minutes). Hand checks against the test machine: `docs/hand-checks.md`.

## Manual check against a real Windows host

1. Start a session with `--metrics metrics.json` and no `--duration`.
2. Disable the host's network adapter (or yours) for about 75 seconds, then re-enable it. A shorter drop usually does not break the TCP connection when the address stays the same, so the session rides through it without a reconnect (see [docs/verification.md](verification.md)).
3. Confirm the log shows `reconnecting` followed by `connected`.
4. Press Ctrl+C and confirm `metrics.json` has exactly one entry in `outages_ms`.
