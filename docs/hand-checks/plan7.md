# Plan 7 hand checks on `nuck10`

One session, laptop against `nuck10`. **Operator** runs the scripts in `scripts/nuck10/` (each
says at its top what it changes on `nuck10` and how to undo it); **You** do what needs a person,
about 15 minutes in all. Every script writes its figures to `target/nuck10-runs/<time>-<what>/`.
The password goes from `rdp_host.txt` straight into the client's `RMSTSC_PASSWORD`; it is never
printed. Targets: "Measurable targets" in `docs/QUIC.md`.

## Before

| # | Who | Step | Expected |
|---|---|---|---|
| 1 | Operator | `cargo build --release -p rmstsc -p rmstsc-gui -p rmstsc-chaos` | Builds |
| 2 | You | Log `test` on to `nuck10` with Windows' own Remote Desktop (mstsc); in that session `query session`, then `tscon <id> /dest:console` | mstsc disconnects; `test` is at the console |
| 3 | Operator | `deploy-standalone.ps1` | The server's log names QUIC on 4390; rule `rmstsc-server-test-QUIC-In` added |

## Plan 5's server (standalone)

| # | Who | Step | Expected |
|---|---|---|---|
| 4 | Operator | `connect-times.ps1 -Count 5` | QUIC median at most TCP + 10 ms; UDP blocked: about TCP + 400 ms, transport `tcp` |
| 5 | Operator | `motion.ps1 -Kind Full`, then `cut.ps1 -Seconds 26` | Pause within 4 s; picture within 1 s of the ports opening; no reconnect |
| 6 | Operator | `limited-link.ps1`, then `limited-link.ps1 -RateMbit 0` | Figures recorded; the picture at most a fifth over 5 Mbit/s; no reconnect |
| 7 | Operator | `headless.ps1 -Seconds 120` | Prints "do the step now" |
| 8 | You | Wi-Fi off, count 30 s, Wi-Fi on | Summary: no reconnect; resumed within 2 s of the laptop's address |
| 9 | Operator | `headless.ps1 -Seconds 90` (skipped with step 10) | As step 7 |
| 10 | You | Plug in the cable, then Wi-Fi off; at the end Wi-Fi on, cable out. **Skipped 2026-12-19:** the laptop has no network port, so the Wi-Fi to cable target stays unmeasured | No reconnect; the stall under 2 s |
| 11 | Operator | `window.ps1` | The window shows the moving text; Transport `QUIC` |
| 12 | You | Watch 10 s; tell Operator, who runs `motion.ps1 -Kind Scroll`; watch 10 s | Smooth, 60 per second by eye |
| 13 | You | Copy text, an image and a file each way (laptop to window, window to laptop) | All arrive |
| 14 | You | Change nuck10's resolution inside the window (Settings, Display), then back; close the window | The picture follows; Operator reads the info panel's rows and redraws per second |
| 15 | Operator | `window.ps1 -Extra --no-own-transport`; You close it after 10 s | Transport says TCP; works as before |
| 16 | Operator | `motion.ps1 -Kind Stop` | |

## The service (Windows sessions)

| # | Who | Step | Expected |
|---|---|---|---|
| 17 | Operator | `just windows-sessions-package` (needs `RMSTSC_DRIVER_CERT` and the fork's clone, `docs/reference.md`) | `target/windows-sessions` built |
| 18 | Operator | `service-install.ps1` | Snapshot taken; install exit 0; 3391 TCP and 4391 UDP open; three rules |
| 19 | Operator | `window.ps1 -Mode Service`, then `motion.ps1 -Kind Full` | The window logs on as `test` inside QUIC; text moves (if not: You start something moving there) |
| 20 | You | Watch 10 s; Win+L in the window, log back on from the window; in the session start a 100 MB file copy and play a video; type a few lines in Notepad meanwhile; close the window | 60 per second by eye; the lock screen shows and works; note gaps in sound or typing |
| 21 | Operator | `cut.ps1 -Seconds 26 -Mode Service` | No reconnect; picture within 1 s; no logon or reconnection in Windows' log |
| 22 | Operator | `cut.ps1 -Seconds 96 -Mode Service` | Windows told the connection broke about 75 s after the stall; one reconnect, a new logon joins the same session |
| 23 | Operator | `connect-times.ps1 -Count 3 -Mode Service`; `limited-link.ps1 -Mode Service` | As steps 4 and 6 |
| 24 | Operator | `headless.ps1 -Seconds 60 -Mode Service`, and 15 s later a second `headless.ps1 -Seconds 20 -Mode Service` in another terminal | The first ends with `server_end_reason=Replaced`, no reconnect |
| 25 | Operator | `window.ps1 -Mode Service` | Logged on |
| 26 | You | Sign out from the Start menu in the window | The window ends with "logged off", no reconnect |
| 27 | Operator | `motion.ps1 -Kind Stop`; `service-uninstall.ps1` | Uninstall exit 0; `test` back at the console; standalone server running; "13 of 13 comparisons the same" |
| 28 | Operator | `deploy-standalone.ps1 -Restore`, only if the old server should come back | Old exe and `start-server.cmd`; QUIC rule gone |

## Not scripted, and why

- Wi-Fi off and on, Wi-Fi to a cable: the laptop's own network; a script that turns Wi-Fi off
  also cuts its own SSH to `nuck10`. `headless.ps1` measures around it.
- 60 frames per second by eye, the lock screen, sound and typing during a copy, the clipboard
  by hand, a sign-out: need a person at the window. Operator never sends keys system-wide.
- A key press during a 20 MB paste on a limited link: needs the server's input-sink times, which
  only the end-to-end tests read.
- 30 minutes of ordinary use: you, any time.

If a script stops halfway: `unblock.ps1` removes any block rule left; `motion.ps1 -Kind Stop`
ends the motion; `service-uninstall.ps1` can be run again.
