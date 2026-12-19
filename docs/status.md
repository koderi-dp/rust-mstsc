# Status

Where each plan stands, what is still to be checked by hand, and the known limits. Plans and
their order: `docs/roadmap.md`; what was run where, with results: `docs/verification.md`.

## Plans

Plan 1 (nine tasks, two review fix passes) is merged into `master`
(2026-12-09). It is verified on x64, on native ARM64, and against a real
Windows host, including a 75 s Wi-Fi drop with one reconnect
(`docs/verification.md`). Each new plan gets its own branch from `master` (see "Rules").

Plan 2 (windowed client, `docs/plans/02-windowed-client.md`)
is merged into `master` (2026-12-10) and verified on Windows ARM64
(`docs/verification.md`). Still to check by hand:
audio playback, AltGr typing, no stuck Alt after switching away. File copy
both ways (against Windows' host and our server) and an image from remote to
local were verified on 2026-12-12 (`docs/verification.md`).

Plan 4 (transport resilience,
`docs/plans/04-transport-resilience.md`) is merged into
`master` (2026-12-10). Still to check by
hand: reconnect time after a 75 s Wi-Fi drop, time to notice a network cut on
the server side (idle and while typing), the NETWORK rows of the info panel.
Left open on purpose: no "TCP + UDP" indicator, connect timeouts unchanged.
UDP became the default on 2026-12-11 (plan 3).

Plan 3 (hardware decode,
`docs/plans/03-hardware-decode.md`) is merged into
`master` (2026-12-11) and verified on Windows ARM64 (`docs/verification.md`).
The window needs no options: it asks about an untrusted certificate, uses
UDP, asks for H.264, composes on the GPU and decodes on the GPU where
DirectX 12 allows, each with a fallback (`crates/rmstsc-gui/src/path.rs`);
`--no-udp`, `--no-h264`, `--no-gpu-compose` and `--no-gpu-decode` turn
pieces off. Put off on purpose (the user, 2026-12-11): H.264 decode on the
CPU slowed 5 to 8 times once while on battery (cause not confirmed), one
6 s stall with GPU decode over UDP, a real driver reset during a session,
the Adreno decoder's wrong output on one synthetic stream, GPU decode on
NVIDIA, Intel and AMD. The performance goal stays 60 frames per second with
GPU decode and a 3 to 5 ms round trip against the test host (`nuck10`, a
physical x64 machine with Intel Iris Xe that runs Windows' own RDP host).

Plan 5 (standalone server,
`docs/plans/05-standalone-server.md`) is merged into
`master` (2026-12-12). The server runs on `nuck10` in the console session of
the account `test`, the client on the laptop. Verified by hand
(`docs/verification.md`): our client and mstsc see the real screen, input,
start with the display asleep, 60 frames per second with H.264 from Intel
Quick Sync over UDP (scrolling text and a full screen of moving text), the
pointer during window drags, the info panel's rows, sound playback, clipboard
text, images and files both ways, a resolution change. Still to check by
hand: sound delay and device switch, network drops of 10 s and 75 s, a killed
client, rotation, the missing UDP firewall rule, lock screen and UAC, more
than one monitor, mstsc with H.264, `--no-gpu-encode`, rate control on a
congested link. Open: AVC444 (coloured thin text), no bandwidth figure for
rate control while graphics go over UDP, a Linux implementation.

Plan 6 (server on real Windows sessions,
`docs/plans/06-windows-sessions.md`) is merged into `master` (2026-12-15).
`rmstsc-server install` registers a service, a listener of Windows' Remote Desktop service
(`RMSTSC-Tcp`, port 3391), IronRDP's protocol provider and its display driver; `uninstall`
removes exactly those, `recover` only the listener. Each logon becomes a Windows session of
its own; a logon of an account that has a session, at the console too, takes that session
over and the console goes to the sign-in screen. Verified on `nuck10` with our client
(`docs/verification.md`): install and uninstall against a snapshot, the picture (H.264 from
the GPU, UDP), sound heard, clipboard text, image and file both ways, the lifecycle (leave,
drop, grace period, takeover, logoff with its reason shown by the client), the pause of
clipboard and sound while the session is locked. The driver is signed with our own
certificate, which `install --trust-driver-certificate` trusts on the machine; `just
windows-sessions-package` builds the folder to install. Still to check by hand: a session
started at a physical keyboard taken over, the monitor during a takeover, unlocking through
the client and sharing resuming in the same connection, a UAC prompt, Ctrl+Alt+End, sound
delay, a real paste in Explorer, mstsc as the client, and plan 5's list above. Limits: a
session Windows' own Remote Desktop has joined cannot be joined through ours, and the other
way round, until it is logged off; a client closed while unread data is in its socket may be
taken for a dropped link (the session then waits out the 60 s grace period). Later: an Inno
Setup installer, a signature for other people's machines, proposing the fork's changes
upstream.

Plan 7 (own transport, `docs/plans/07-own-transport.md`) is done (2026-12-19). Between our
client and our server the whole RDP session can run inside one QUIC connection, with input and
picture on streams of their own; `--own-transport` on both sides turns it on, it is off by
default, and where UDP is blocked the client falls back to TCP. Checked by hand on `nuck10` in
both server modes (`docs/verification.md`, "Plan 7: the hand checks"): connecting, the fallback,
a link cut of 26 s and Wi-Fi off for 48 s without a reconnect, a cut of 96 s that rejoins the
same Windows session, takeover, sign-out, clipboard, sound, a resolution change, install and
uninstall against a snapshot. Not checked: Wi-Fi to a cable, the lock screen over it, half an
hour of ordinary use, Linux and x64 clients by hand.

Why it is not the default yet: a full screen of new random text at 2560 x 1600 (400 KB a frame)
runs at about 34 frames a second over Wi-Fi, the target being 60; and at a 50 ms round trip with
packet loss the frame rate falls far under its target. Datagrams with repair data (task 15) are
postponed; the cheaper first step there is more frames in flight.

Limits: after a drop longer than 75 s the client may come back over TCP for that session (QUIC
was not answered while the link was down, which it remembers for 5 minutes); the first frame of a
session, and the first change after the screen was still, are sent sharp, which takes seconds on
a link of a few Mbit/s.

## Known limits of the transport (from plan 4)

- A silently dead link: the session socket now has TCP keepalive (probe after
  5 s idle, dropped after 5 unanswered probes) and a 15 s bound on
  unacknowledged data (`LIVENESS` in `ironrdp_engine.rs`), so the OS should
  end the connection within about 15 s. The settings are verified to be on
  the socket; the time to notice a really dead link is not yet measured by
  hand. It cannot be tested through `rmstsc-chaos`: the proxy's own kernel
  answers keepalive probes and acknowledges data. `--silence-timeout` stays
  off by default (IronRDP has no probe a server must answer).
- A drop shorter than those limits with an unchanged address does not break
  TCP, so it causes no reconnect; see `docs/verification.md`.
- After a long drop, the next attempt now starts when the route to the server
  returns (`network.rs`) instead of waiting out the backoff, which cost
  16.8 s on the real host. Not yet measured by hand.
- UDP is on by default (`--no-udp` turns it off) and is set up alongside the
  connection, so an unanswered offer no longer delays connecting. Version 2
  is offered: the only one the test host answers. With UDP up, the info
  panel's traffic rows describe only the TCP connection; the round trip has
  a row per transport (the UDP transport's own estimate, and TCP's lowest
  and smoothed values from the OS).
