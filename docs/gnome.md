# GNOME server design and feasibility checks (Plan 9)

> **Status: draft for approval (2026-12-19). No product code has been written and nothing has
> been run on a GNOME machine.** Everything under "Facts checked" was read in the sources named
> there, not tried. Tasks 1 to 3 are gates that try it; the tasks after them assume the gates
> pass and are rewritten if one does not. **Decided by the user (2026-12-19): the logon is TLS
> with PAM, the port is 3391, the test machine runs Ubuntu 26.10, monitors that cannot be
> turned off show the lock screen, and the work starts after plan 7.** Which machine and GPU
> is still open.

**Goal:** `rmstsc-server` runs on a Linux machine with GNOME 50 or later and behaves towards
the user as Windows' Remote Desktop does. A logon with the user's name and password:

- **joins the session the user already has**, locked or not, with its windows as they are. No
  "Session Already Running, Force Stop" question, which is what GNOME's own server asks.
- **starts a session** when the user has none, on the machine's own seat, so that the user can
  later sit down at the machine and unlock it there.
- shows the desktop at the **client's resolution and scale**, on a virtual monitor, while the
  machine's own monitors are off.
- on disconnect turns the monitors back on and **locks the session**.

It keeps the server's TLS, graphics pipeline, UDP side channel, liveness, rate control and the
reconnect rules. The numbers to hold on the local network are the same as on Windows: 60 frames
per second and a 3 to 5 ms round trip, with H.264 from the GPU.

No change to GDM, Mutter or GNOME Shell is planned. If a gate shows one is needed, it is a
decision for the user before any patch is written (see "Later").

[GitHub milestone](https://github.com/koderi-dp/rust-mstsc/milestone/8) tracks scope and progress.
The numbered tasks below describe design constraints and validation procedures.
They do not indicate completion.

## In scope

- A system service (root) that listens, checks the logon and manages the session, and an agent
  in the user's session for the screen, input, clipboard and sound: the shape of plan 6.
- Linux implementations in `rmstsc-platform` of the interfaces the server's core already has.
- A hardware H.264 encoder for Linux (VA-API first) in the fork's `ironrdp-egfx-native`.
- `rmstsc-server install` and `uninstall` on Linux (unit files, the PAM file).
- A way to run the server inside a logged-on session without the service, for tests, as
  plan 5's standalone server is on Windows. Not a product.

## Out of scope

- Desktops other than GNOME (KDE, wlroots), X11 sessions, GNOME before 50.
- Machines without a graphics device on their seat (the headless path; see "Later").
- More than one monitor on the client, rotation.
- Packages (deb, rpm) and a repository of ours.
- NVIDIA's encoder, Vulkan Video, AVC444.
- File copy through the clipboard (text and images are in; files come later).
- Kerberos.

## Facts checked while writing this plan (2026-12-19)

Read in the `main` branches of GNOME's repositories on that day, and in our pinned fork.

### GNOME's own server (`gnome-remote-desktop` 51.1)

- Remote login always makes a new headless session through GDM. `gnome-shell`'s
  `js/gdm/loginDialog.js` and `conflictingSessionDialog.js` show "Session Already Running" with
  "Force Stop" when the user has a session. GNOME's tracker (issue 180) lists sessions that
  move between a monitor and a remote connection as future work.
- It accepts NLA only, against credentials of its own, and sends H.264 only with a hardware
  encoder (VA-API, Vulkan, NVENC), else RemoteFX Progressive. It has no UDP.

### Mutter

- `org.gnome.Mutter.ScreenCast` has `RecordMonitor` and `RecordVirtual`. `RecordVirtual` makes a
  virtual monitor; the stream's size is its size, and without the `modes` property the stream
  is resizable. Cursor modes: hidden, embedded, metadata. The pictures come over PipeWire.
- `org.gnome.Mutter.RemoteDesktop` sessions give input through libei (`ConnectToEIS`), the
  clipboard (`EnableClipboard`, `SetSelection`, `SelectionRead`, `SelectionWrite`,
  `SelectionOwnerChanged`, `SelectionTransfer`), the lock-key states and the keymap.
- `org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig` has a temporary method (1), which is
  not written to the user's monitor settings.
- No sender check was found in `meta-remote-desktop.c` or `meta-dbus-session-manager.c`: a
  process of the session's user on the session bus can call them. Gate 1 confirms it.
- `gnome-shell`'s `js/ui/main.js` inhibits remote access while the session mode forbids
  screencasts (the lock screen) unless the backend is headless. `js/ui/screenShield.js` unlocks
  on logind's `Unlock` signal, except for a lock set by parental controls.

### GDM (50 and later)

- `org.gnome.DisplayManager.LocalDisplayFactory.CreateUserDisplay(user)` makes a display on
  `seat0` with that user as its autologin user (`daemon/gdm-local-display-factory.c`). It fails
  with "There's already an opened session" when the user has a graphical session. GDM's tool
  `gdm-new-session <user>` makes this call; with `--headless` it calls the remote factory.
  The tool was added on 2025-11-04.
- The D-Bus policy (`data/gdm.conf.in`) lets only root send to the factory. GDM then checks the
  polkit action `org.gnome.displaymanager.displayfactory.manage-user-displays` (default:
  administrator); GDM's own rule grants it to `gnome-headless-session@<user>.service`.
  A root caller is expected to pass; gate 2 confirms it.

### Our code and the fork

- The server's core reaches the OS only through interfaces: `ScreenAccess` and `ScreenSource`
  (`screen.rs`), `InputSink` (`input.rs`), `ScreenEncoder` (`h264.rs`), `ClipboardAccess`,
  `SoundAccess`, `AllowedAccount`, and the service's `SessionSource`, `AgentLauncher`,
  `AgentConnector`, `LogonHandoff`. `ScreenSource::source_encoder` already allows an encoder
  that lives with the agent. `rmstsc-platform/src/linux/` holds only `link.rs` today.
- Our client sends its size and scale at connect and on every resize
  (`SessionInput::Resize`). The server does nothing with the scale today.
- **Logon.** Every mode of `Authentication` runs CredSSP (NLA). On Windows the OS checks the
  NTLM exchange (`CredsspBackend::Windows`). The portable backend (`CredsspBackend::Rust`)
  needs the account's password on the server. Linux keeps no password that NTLM can be checked
  against (`/etc/shadow` holds a different kind of hash), and the server cannot read the
  delegated password without finishing NTLM. So NLA with the machine's own accounts does not
  work on Linux as it does on Windows. Hence decision 1.

## The design

### Processes

- **The service** (`rmstsc-server service`, a systemd system unit, root): listener on port
  3391, TLS, the
  logon check, the user's session found through logind, GDM asked for a session when there is
  none, logind asked to unlock and lock. It holds the RDP connection, as on Windows.
- **The agent** (`rmstsc-server agent`, a systemd user unit wanted by the graphical session,
  as the session's user): Mutter's D-Bus interfaces, PipeWire, libei, the clipboard, sound and
  the encoder. It connects to the service's Unix socket; the service checks the peer's user
  id against the session's user. The agent link's messages are the ones plan 6 defined.

### A connection

1. Logon checked (decision 1). A wrong password is refused and never retried.
2. logind is asked for the user's graphical session.
   - **One exists:** logind `Unlock` for it. Wait until the agent reports that Mutter allows
     remote access.
   - **None:** GDM `CreateUserDisplay(user)`. Wait for the session and its agent. The session
     comes up unlocked on the machine's monitors, so step 3 follows at once (see risks).
3. The agent makes a virtual monitor of the client's size and scale, applies a temporary
   monitor configuration with only that monitor on, and starts the stream.
4. Session runs. A client resize changes the virtual monitor's size and scale.
5. **Disconnect, or the grace period after a dropped link ending (60 s, as in plan 6):** the
   agent restores the monitor configuration it found and the service asks logind to lock the
   session. A client that comes back within the grace period finds everything as it was.

The monitors must come back and the session must be locked whatever fails: the agent restores
on its own when the service's socket closes, and the service locks when the agent's socket
closes. Both have a test.

### Logon (decided 2026-12-19)

**TLS without NLA.** The client sends the name and password in the Client Info
PDU inside TLS, and the service checks them with PAM (a service file of our own,
`/etc/pam.d/rmstsc-server`) before any channel is joined. This is what xrdp does. The fork's
acceptor already reports where credentials came from (`CredentialOrigin::ClientInfo`). Windows
keeps NLA; only the Linux server offers this mode.

### Where code lives

- `rmstsc-platform/src/linux/`: `capture.rs` (Mutter and PipeWire), `inject.rs` (libei),
  `clipboard.rs`, `sound.rs`, `logon.rs` (PAM), `session.rs` (logind, GDM), `monitors.rs`,
  `install.rs`. The OS-neutral files beside them choose by `cfg(target_os)` as they do now.
- `rmstsc-server`: no OS types, as now. New code only where an interface is missing a notion
  Linux needs (the client's scale reaching the screen source; "unlock" and "lock").
- The fork's `ironrdp-egfx-native`: the VA-API encoder, next to the Media Foundation one.
- Crates to evaluate in task 4: `zbus` (D-Bus), `pipewire` (binds the C library), `reis`
  (libei's protocol in Rust), a PAM binding. What needs `unsafe` stays in the platform crate.

## Global constraints

- The rules in `AGENTS.md` hold. A password never reaches arguments, logs, metrics or debug
  output; it is held in a `Secret`, given to PAM once and wiped. A wrong password is never
  retried. The reconnect cookie stays inside IronRDP.
- `unsafe` only in `rmstsc-platform` (and the fork's native encoder crate, under the fork's
  rule), each block with a `// SAFETY:` comment and a test.
- The workspace still builds and passes its tests on Windows; nothing Linux-only leaks out of
  `cfg(target_os = "linux")`. Linux libraries the build needs are added to the CI job's
  package list in the same commit that needs them.
- Fork changes are made in a clone of the fork, tested there, pushed, then pinned here.
- Tests first; no test weakened.
- **Safety of the test machine.** Before a step that changes monitors, locks or GDM: SSH works,
  and the undo is written down (`loginctl`, restarting GDM). A step that could leave the
  machine with its monitors off is tried first with a timer that restores them.
- No hand check sends keys system-wide.

## Stage 0: gates (by hand, on a GNOME 51 machine)

Needed: a physical machine with Ubuntu 26.10, a monitor, a GPU with VA-API, SSH.
The gates use small throwaway scripts (`gdbus`, `busctl`, `loginctl`, a PipeWire viewer); none
of it is product code. Results go into this file as "Gate results" and into
`docs/verification.md`.

### Task 1: Gate: take over a local session

Logged on at the machine, session locked. From SSH as that user and as root:

- logind `Unlock` removes the lock screen (as the user; as root).
- A `RecordVirtual` stream of 2560x1600 appears and shows the desktop; `ConnectToEIS` moves the
  pointer.
- A temporary `ApplyMonitorsConfig` with only the virtual monitor turns the real monitors off;
  restoring it turns them on. Where the windows end up each time is written down.
- Scale 150% on the virtual monitor: accepted or refused, and whether fractional scaling has to
  be switched on first on Ubuntu.
- Changing the stream's size mid-stream resizes the monitor.
- logind `Lock` locks; what the agent sees then.

**Passes when** all of it works without touching GNOME's sources. If monitors cannot be turned
off this way, the work goes on with the monitors staying on and showing the lock screen
(decision 4); the gate then also tries whether that can be done while the session is in use
through the client.

### Task 2: Gate: start a session on the seat

Nobody logged on, sign-in screen showing. As root: `gdm-new-session <user>`.

- The session starts on the seat; what the monitor shows and for how long before it can be
  blanked or locked.
- Whether a user unit wanted by the graphical session starts in it.
- With the sign-in screen up, and with another user active at the console: what happens.
- The login keyring: locked or not. Whether anything asks for a password.
- Sitting down afterwards: the lock screen takes the user's password and the session is there.
- A second call for the same user is refused; the takeover of task 1 works on this session.

**Passes when** a session exists that task 1's steps can take over and the user can later
unlock at the machine.

### Task 3: Gate: a logon without NLA

A throwaway server from the fork's examples with TLS only.

- mstsc connects, and whether it asks for the password itself or shows a warning.
- Our client connects (it may need an option to allow a server without NLA; if so that is a
  task of its own, with a test).
- A PAM check of the received password from a root process with our own service file works for
  a local account, and a wrong one is refused once.

**Passes when** both clients log on. If mstsc will not, decision 1 goes back to the user.

## Stage 1: the session's screen and input

### Task 4: The Linux build

Choose the crates (see "Where code lives") by building a ten-line use of each. Add the
libraries to CI's package list. Decide how tests get a compositor: a headless Mutter with
PipeWire under `dbus-run-session` on the CI runner (Ubuntu 24.04's Mutter is older than 50, so
this covers capture and input, not GDM). **Done when** an empty `linux/capture.rs` builds on
Linux and Windows, and a test starts the headless compositor in CI or the reason it cannot is
written here.

### Task 5: Capture

`ScreenAccess` and `ScreenSource` for Linux: a remote desktop session, a `RecordVirtual` stream
with cursor metadata, frames and their changed rectangles from PipeWire, `copy_to_memory`,
`Restarted` when the stream is renegotiated. Frames in memory first; frames on the GPU
(DMA-BUF) are exposed for task 13. Failing tests first against the headless compositor: a
picture arrives; a change reports its rectangle; the pointer's shape and position arrive.

### Task 6: Input

`InputSink` over libei: RDP scancodes to evdev key codes, absolute and relative motion on the
virtual monitor, buttons, both wheels, `release_all`, lock keys set to the client's. Failing
tests first: each kind of event reaches a libei receiver; held keys are released when the sink
is dropped.

### Task 7: First picture

The server run inside a logged-on session (the test mode), software H.264 and the bitmap path,
our client on another machine. End-to-end test with the headless compositor: the client sees
the picture and a key press reaches the session. **Done when** the desktop is usable by hand.

## Stage 2: the service and the session's life

### Task 8: The service and the agent

The systemd units, the Unix socket with the peer's user id checked, the agent link on Linux,
the PAM logon (decision 1), `install` and `uninstall`. Failing tests first: a wrong password is
refused and asked of PAM once; an agent of another user is refused; the password is not in any
log line, argument or environment.

### Task 9: Taking over

Steps 2, 3 and 5 of "A connection" for a session that exists: unlock, the virtual monitor, the
real monitors off, restore and lock on disconnect, the grace period. Failing tests first with
fakes for logind and the monitor interface: the order of the calls; restore and lock on a
dropped agent, a dropped service and a killed client; a parental-control lock is reported to
the client as a refusal with its reason.

### Task 10: Starting a session

`CreateUserDisplay` when the user has no session, waiting for the agent with a time limit, the
monitors off at once. Failing tests first with a fake GDM: the call is made only when logind
shows no session; a session that never produces an agent ends the logon with a reason and is
not left running unlocked.

### Task 11: Resolution and scale

The client's size and scale at connect and on resize reach the virtual monitor. A scale the
compositor refuses falls to the nearest it offers, and the info panel says which. Failing tests
first: a resize renegotiates the stream and the client gets the new size; 150% is applied where
offered.

## Stage 3: the rest of the session

### Task 12: Clipboard

Text and images both ways through the remote desktop session's selection calls, paused while
no client is connected. Tests as for the Windows clipboard, against the headless compositor.

### Task 13: GPU encode

In the fork: a VA-API H.264 encoder that takes the capture's DMA-BUF, with the bitstream rules
the Media Foundation encoder follows (what mstsc requires, full-range BT.709 signalled). Then
pinned here and chosen by `open_encoder` on Linux, with software as the fallback. Tests in the
fork: the stream decodes to the input picture; a frame is never copied to memory on the way.

### Task 14: Sound

Capture of the session's output through PipeWire. While a client is connected the default
output is a sink of ours, so nothing plays at the machine; the user's default is restored on
disconnect. Failing test first: restore after a killed agent.

### Task 15: Verification and docs

By hand on the test machine, with our client and with mstsc: the lifecycle in both directions
(local then remote, remote then local), a drop of 10 s and of 75 s, a killed client, 60 frames
per second and the round trip, sound, clipboard, resize, 150%. `docs/verification.md`,
`docs/reference.md` (install, the PAM file, the firewall), `AGENTS.md` (state, rules, what is
easy to get wrong).

## Open risks

- **The unlocked moment.** A session GDM starts for us is unlocked on the machine's monitors
  until we blank them. Gate 2 measures it. If it is too long, the session must be locked first
  and unlocked only once the monitors are off.
- **Monitors left off.** A crash between "off" and "restore" leaves a machine nobody can use
  locally. The temporary configuration and the two socket rules are the defence; gate 1 shows
  whether a restart of the agent can always restore.
- **Fractional scale.** Upstream Mutter offers 150% only with an experimental feature switched
  on. Without it the client's 150% becomes 100% or 200%.
- **The keyring.** A session started without a password typed into GDM probably has a locked
  login keyring; applications may then ask for it.
- **GNOME's interfaces are not a stable API.** Mutter's and GDM's D-Bus interfaces are used by
  GNOME's own programs and change between releases. Each GNOME release needs a pass of the
  hand checks.
- **Logon without NLA** moves the password check after the TLS handshake and makes the
  server's certificate the only thing that tells the client whom it gives the password to.
- **CI** can test capture and input against a headless Mutter, not GDM, logind's lock, real
  monitors or the GPU encoder. Those stay hand checks.

## Later

- The headless path for machines without graphics (`gnome-headless-session@`), and with it the
  one case that does need a change in GNOME: a session started headless and later used at the
  machine. A patch would be proposed upstream and, until merged, shipped as rebuilt
  distribution packages in a repository of ours; the server detects it at run time.
- Packages and a repository. NVIDIA's encoder, Vulkan Video, AVC444. Files through the
  clipboard. Kerberos, which would bring NLA back for domain machines. KDE.

## Decisions

Taken by the user on 2026-12-19:

1. **The logon: TLS without NLA, the password checked by PAM.** Not taken: NLA with a password
   enrolled once in `rmstsc-server`; Kerberos only.
2. **The test machine runs Ubuntu 26.10.** Fedora is not tried in this plan.
3. **The port is 3391**, as on Windows.

4. **Monitors that cannot be turned off** (if gate 1 says so): go on, with the lock screen
   showing on them.
5. **The plan's place: after plan 7.** It depends on plans 5 and 6.

Still open (the user):

6. **Which machine and which GPU.** A physical machine with a monitor and VA-API; nothing here
   runs in WSL. The gates cannot start without it.
