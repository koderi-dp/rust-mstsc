# Plan 7 hand checks on the test host

Setup, once: copy `tools/lab.example.toml` to `lab.toml` at the repository root (not tracked)
and fill in the test host's name, address, SSH account and key, and the test account.

One session, laptop against the test host. **Operator** runs `python tools/lab.py <subcommand>`
(each subcommand's `--help` says what it changes on the test host and how to undo it); **You**
do what needs a person, about 15 minutes in all. Every run writes its figures to
`target/lab-runs/<time>-<what>/`. The password goes from `rdp_host.txt` straight into the
client's `RMSTSC_PASSWORD`; it is never printed. Targets: "Measurable targets" in `docs/QUIC.md`.

## Before

| # | Who | Step | Expected |
|---|---|---|---|
| 1 | Operator | `cargo build --release -p rmstsc -p rmstsc-gui -p rmstsc-chaos` | Builds |
| 2 | You | Log `test` on to the test host with Windows' own Remote Desktop (mstsc); in that session `query session`, then `tscon <id> /dest:console` | mstsc disconnects; `test` is at the console |
| 3 | Operator | `python tools/lab.py deploy` | The server's log names QUIC on 4390; rule `rmstsc-server-test-QUIC-In` added |

## Plan 5's server (standalone)

| # | Who | Step | Expected |
|---|---|---|---|
| 4 | Operator | `python tools/lab.py connect-times --count 5` | QUIC median at most TCP + 10 ms; UDP blocked: about TCP + 400 ms, transport `tcp` |
| 5 | Operator | `python tools/lab.py motion full`, then `python tools/lab.py cut --seconds 26` | Pause within 4 s; picture within 1 s of the ports opening; no reconnect |
| 6 | Operator | `python tools/lab.py limited-link`, then `python tools/lab.py limited-link --rate-mbit 0` | Figures recorded; the picture at most a fifth over 5 Mbit/s; no reconnect |
| 7 | Operator | `python tools/lab.py headless --seconds 120` | Prints "do the step now" |
| 8 | You | Wi-Fi off, count 30 s, Wi-Fi on | Summary: no reconnect; resumed within 2 s of the laptop's address |
| 9 | Operator | `python tools/lab.py headless --seconds 90` (skipped with step 10) | As step 7 |
| 10 | You | Plug in the cable, then Wi-Fi off; at the end Wi-Fi on, cable out. **Skipped 2026-12-19:** the laptop has no network port, so the Wi-Fi to cable target stays unmeasured | No reconnect; the stall under 2 s |
| 11 | Operator | `python tools/lab.py window` | The window shows the moving text; Transport `QUIC` |
| 12 | You | Watch 10 s; tell Operator, who runs `python tools/lab.py motion scroll`; watch 10 s | Smooth, 60 per second by eye |
| 13 | You | Copy text, an image and a file each way (laptop to window, window to laptop) | All arrive |
| 14 | You | Change the test host's resolution inside the window (Settings, Display), then back; close the window | The picture follows; Operator reads the info panel's rows and redraws per second |
| 15 | Operator | `python tools/lab.py window -- --no-own-transport`; You close it after 10 s | Transport says TCP; works as before |
| 16 | Operator | `python tools/lab.py motion stop` | |

## The service (Windows sessions)

| # | Who | Step | Expected |
|---|---|---|---|
| 17 | Operator | `just windows-sessions-package` (needs `RMSTSC_DRIVER_CERT` and the fork's clone, `docs/reference.md`) | `target/windows-sessions` built |
| 18 | Operator | `python tools/lab.py service-install` | Snapshot taken; install exit 0; 3391 TCP and 4391 UDP open; three rules |
| 19 | Operator | `python tools/lab.py window --mode service`, then `python tools/lab.py motion full` | The window logs on as `test` inside QUIC; text moves (if not: You start something moving there) |
| 20 | You | Watch 10 s; Win+L in the window, log back on from the window; in the session start a 100 MB file copy and play a video; type a few lines in Notepad meanwhile; close the window | 60 per second by eye; the lock screen shows and works; note gaps in sound or typing |
| 21 | Operator | `python tools/lab.py cut --seconds 26 --mode service` | No reconnect; picture within 1 s; no logon or reconnection in Windows' log |
| 22 | Operator | `python tools/lab.py cut --seconds 96 --mode service` | Windows told the connection broke about 75 s after the stall; one reconnect, a new logon joins the same session |
| 23 | Operator | `python tools/lab.py connect-times --count 3 --mode service`; `python tools/lab.py limited-link --mode service` | As steps 4 and 6 |
| 24 | Operator | `python tools/lab.py headless --seconds 60 --mode service`, and 15 s later a second `python tools/lab.py headless --seconds 20 --mode service` in another terminal | The first ends with `server_end_reason=Replaced`, no reconnect |
| 25 | Operator | `python tools/lab.py window --mode service` | Logged on |
| 26 | You | Sign out from the Start menu in the window | The window ends with "logged off", no reconnect |
| 27 | Operator | `python tools/lab.py motion stop`; `python tools/lab.py service-uninstall` | Uninstall exit 0; `test` back at the console; standalone server running; "13 of 13 comparisons the same" |
| 28 | Operator | `python tools/lab.py deploy --restore`, only if the old server should come back | Old exe and `start-server.cmd`; QUIC rule gone |

## Not scripted, and why

- Wi-Fi off and on, Wi-Fi to a cable: the laptop's own network; a script that turns Wi-Fi off
  also cuts its own SSH to the test host. `headless` measures around it.
- 60 frames per second by eye, the lock screen, sound and typing during a copy, the clipboard
  by hand, a sign-out: need a person at the window. Operator never sends keys system-wide.
- A key press during a 20 MB paste on a limited link: needs the server's input-sink times, which
  only the end-to-end tests read.
- 30 minutes of ordinary use: you, any time.

If a run stops halfway: `python tools/lab.py unblock` removes any block rule left;
`python tools/lab.py motion stop` ends the motion; `python tools/lab.py service-uninstall` can be
run again.
