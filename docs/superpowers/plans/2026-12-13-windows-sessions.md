# Server on Real Windows Sessions Implementation Plan (plan 6)

**State (2026-12-15): done on its branch.** What was built and tried is in
`docs/verification.md` (the sections named "Plan 6"); what is left to check by hand and the
limits are in `CLAUDE.md`, "State and next". The task texts below are the plan as written
before the work, not a record of it; where they differ, the code and those two files are right.
Decisions taken along the way: the grace period after a dropped link is 60 s, the port is 3391,
both rules of decision 9 are in `CLAUDE.md`, the driver is signed with our own certificate
that `install --trust-driver-certificate` trusts on the machine.

> **Status: draft for approval (2026-12-13). No product code has been written.** The user chose
> real Windows sessions as the goal and approved gate 2, which was run on 2026-12-13 and passed
> (see "Gate 2: results"); everything it installed on `nuck10` was removed again. **The user
> then chose Windows sessions only (2026-12-13): the console mode as a product is dropped
> (tasks 6 and 9), and plan 5's standalone server stays as it is for testing.** The other
> decisions at the end are open and belong to the user. Task 1 is still a gate. An independent
> review of this draft was made on 2026-12-13 and its findings are worked in.

**Goal:** `rmstsc-server` becomes a service that starts with Windows and gives each logon a
real Windows session: the client's user name and password start or rejoin that user's own
Windows session, as Windows' Remote Desktop does, through IronRDP's TermService protocol
provider and its display driver. The session has a virtual display and does not depend on the
machine's monitor. It needs no logged-on desktop, no `tscon` and no scheduled task.

The work is in two parts. **The building blocks** (tasks 3, 4, 5, 7 and 8; headed "stage 1"
below) are the service, the agents it starts inside a session, the link between them, the
secure desktop, and clipboard and sound through the user's agent. **The sessions** (tasks 10
to 16; "stage 2") plug the service into Windows' Remote Desktop service. Until the second part
exists, the building blocks are tried with a development switch on the console session of the
logged-on user (see task 6's note); that switch is not a product.

**Plan 5's standalone server stays unchanged** (`rmstsc-server` without a subcommand, started
inside a logged-on user's session): it shares the console screen and is kept for testing and
comparison.

The service keeps plan 5's TLS, CredSSP, graphics pipeline, UDP side channel, liveness and rate
control. Capture and the GPU encoder are kept if the gates show they work where the agents run;
the reconnect cookie is kept with new rules (it was safe in plan 5 only because one account
could log on). The numbers to hold are the same: 60 frames per second and a 3 to 5 ms round
trip on the local network.

The roadmap's line for plan 6 is "evaluate and harden IronRDP's TermService provider and
display driver". Tasks 10 to 16 are that; the building blocks are our own work that those
tasks need.

## Gate 2: results (2026-12-13)

Upstream's stack, unmodified, built from the fork clone at the pinned commit and run on
`nuck10` (Windows 11 Pro 10.0.26300, memory integrity on, no test-signing mode). Commands and
log lines: `docs/verification.md`, "Plan 6, gate 2". Where a sentence further down still says
"not confirmed" or "gate 2 answers it" about one of these points, this section is the answer.

- **Windows 11 Pro loads a third-party provider and creates sessions through it.** No Windows
  Server machine and no Session Host role are needed. Windows' own listener on 3389 kept
  working beside ours.
- **The driver package installs and loads without test-signing mode**, signed with a
  self-signed certificate of ours that the machine trusts. No reboot.
- **A logon makes a real session** with its own desktop on the IronRDP display; upstream's
  companion showed it to our client.
- **Plan 5's server works inside such a session** as the logged-on user: Desktop Duplication on
  the IronRDP display, Intel Quick Sync with GPU input, UDP. Frames per second under motion
  were not measured.
- **The three crates build for x64** with toolchain 1.100.1 and the Driver Kit 10.0.26100.
  `WDF_TIMER_CONFIG` matches the header; the suspicion below was wrong.

What it adds to the tasks:

1. **The domain must be filled in** (task 11, and task 10 if the provider is the better place).
   A client that sends a user name without a domain passes CredSSP (NTLM resolves the account),
   but Winlogon refuses the same credentials with "The username or password is incorrect"
   (sub-status: no such user). The credentials handed to TermService carry the domain that
   CredSSP resolved, or the machine's name for a local account. Failing test first: a logon
   with an empty domain reaches the stand-in with the resolved one.
2. **Windows' "Another user is signed in ... sign in anyway?" prompt** (tasks 11 and 14). With
   someone active at the console, the new session stops at this prompt on its logon desktop and
   Windows ends it after 30 s. The client must see the logon desktop and be able to answer, so
   capture and input as SYSTEM (tasks 3 and 7) have to be running in the new session before the
   logon completes, not after it as in upstream's companion.
3. **Session arbitration** (task 14). An account with a disconnected session from the console
   got a second session through our listener; a later logon was joined to the session made
   through our listener, after a temporary session that then disappeared. The provider's answer
   to `SessionArbitrationEnumeration` decides this; what it should answer on a machine where
   the account is also used at the console is to be designed in task 14, with the session
   numbers changing mid-logon as recorded.
4. **Polling** (task 11). The provider asks for new connections every 350 ms and for the
   RemoteApp settings about 25 times per connection; credentials several times.
5. **Refused channels do not stop the logon** (task 15): `RDPDR`, `PNPDR`, `URBDRC`,
   `TextInput_ServerToClientDVC` and `RDCamera_Device_Enumerator` were all refused. The last
   one costs a 3 s wait per connection; task 10 makes the refusal immediate.
6. **No pointer device** (task 10): on a machine without a mouse the provider cannot open one;
   the logon went on. To be checked again with input in task 11's hand check.

Not covered by the gate, still open: mstsc; input, sound and clipboard through the provider; a
second account; a logon Windows refuses; `SendSAS` into a session; ARM64 builds; the fork's
unit tests; the driver's other structures against the headers.

## In scope

- A Windows service with per-session helper processes ("agents") that capture, encode and
  inject input for it.
- Stage 2 side by side with Windows' own Remote Desktop: our listener is a second WinStation
  listener on our own port; `RDP-Tcp` on 3389 is never changed.
- Hardening the provider and the driver in our fork, each change small enough to propose
  upstream.
- Install, uninstall and recovery, with SSH kept as the way back into `nuck10`.
- The hand checks plan 5 put off until this plan (`docs/verification.md`).

## Out of scope

- Replacing `RDP-Tcp` or listening on 3389.
- More than one client at a time. Windows 10/11 client editions allow one interactive session,
  and our server is built on one `ironrdp-server` instance, which serves one client at a time
  on every edition. Several sessions at once on Windows Server would be a plan of its own.
- RemoteApp, drives, printers, smart cards, cameras, WebAuthn (the provider has bridges for
  them; later).
- More than one monitor, rotation and scaling of the virtual display; changing its size during
  a session.
- A driver signature that other people's machines accept without preparation (decision 3).
- Taking frames from the display driver's swap chain instead of capturing in the session
  (described under "Later"; pulled in only if capture in the session fails).
- AVC444, a Linux server, an installer package (MSI).

## Facts checked while writing this plan (2026-12-13)

Sources: the fork's code at the pinned commit `4af131df` (read, **not built or run**); upstream
`Devolutions/IronRDP` on GitHub; Microsoft Learn; `nuck10` over SSH, read-only. Each fact says
which. "Not confirmed" means exactly that.

### What exists in the fork (`server/termsrv`, code)

Added upstream on 2026-11-09 in one pull request (2381, about 38,000 lines, one author). Since
our base upstream has touched it three times, all incidental (a dependency update, an input
fix, release preparation). It is licensed MIT or Apache-2.0 like the rest of IronRDP, so it is
ours to change in the fork, and changes can be proposed upstream. Upstream calls it
experimental and tests it only against a Windows Server virtual machine. All four crates are
members of the fork's workspace.

| Crate | What it is | Size | `unsafe` |
|---|---|---|---|
| `ironrdp-wtsprotocol-provider` | A COM DLL that TermService loads; implements the protocol provider interfaces | 7,400 lines | about 220 blocks, 44 or more without a safety comment |
| `ironrdp-wtsprotocol-ipc` | Messages between provider and companion (JSON over a named pipe) and the display-size file format | 370 lines | none |
| `ironrdp-termsrv` | The "companion": accepts RDP connections with `ironrdp-server`, hands credentials to the provider, starts a helper in the session | 12,800 lines, 7,700 of them in `main.rs` | about 260 |
| `ironrdp-idd` | A user-mode indirect display driver (UMDF 2, IddCx), the session's monitor | 4,300 lines | about 340, hand-written bindings |

**Whether they build for x64 and ARM64 on our toolchain is not answered.** Nothing was built
(the brief forbade changes, and the driver needs the Driver Kit, which the laptop lacks). From
reading: the provider, the messages crate and the companion contain nothing specific to one
architecture; the driver's INF and catalog are x64 only. Upstream's CI builds none of them for
ARM64. Gate 2 builds them.

**The provider** (code):

- Implements `IWRdsProtocolManager`, `IWRdsProtocolListener`, `IWRdsProtocolConnection`, the
  licence connection, the logon error redirector and `IWRdsWddmIddProps` (the hook that names
  the display driver). Not implemented: shadowing, `AuthenticateClientToSession`,
  `SessionArbitrationEnumeration` (Windows then applies its own rules), licence exchange (it
  returns an empty licence and relies on what TermService does with that).
- Registered by a script: a registry key
  `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\<listener>` cloned from
  `RDP-Tcp`, with `LoadableProtocol_Object` set to the provider's CLSID and the kernel
  transport blanked, plus the CLSID under `HKLM\SOFTWARE\Classes\CLSID`. It runs inside
  TermService's process (account NetworkService), the same process that serves `RDP-Tcp`.
  Removal is a second script that deletes those keys.
- **No panic is caught.** A panic in any COM method ends TermService, and with it every remote
  logon on the machine, 3389 included, until the service restarts.
- **The install script can destroy `RDP-Tcp`.** Given `-ListenerName RDP-Tcp` it rewrites the
  built-in listener; the uninstall script deletes whatever listener it is given.
- **Logon and credentials.** The companion does CredSSP with Windows' own Negotiate and so
  receives the user name and password the client delegates. The provider fetches them over the
  control pipe and gives them to Winlogon through `GetClientData`, `GetUserCredentials` and an
  undocumented serialized form. Microsoft documents `GetUserCredentials` as taking a plaintext
  password. So the server passes the user's plaintext password to TermService: that is how the
  documented interface works, not a shortcut of this code.
  - The provider fetches the credentials **more than once** per connection: once on the
    listener's thread only to see that they exist (the result is thrown away), and again when
    TermService asks.
  - It keeps the password in memory for the life of the connection object and never wipes it.
  - It never writes the password to a log directly, but the message type that carries it
    derives `Debug`, and five error paths format unexpected messages with `{:?}`.
  - The password crosses the pipe as JSON text in ordinary buffers on both sides.
- Each command opens its own connection to the control pipe; there is no long-lived connection
  and no version exchange.
- The provider opens the control pipe without checking who serves it. The companion creates it
  for SYSTEM and NetworkService and accepts any caller running as one of those two accounts,
  so any other service running as NetworkService could ask for a pending connection's password
  by guessing its number. Not confirmed whether either gap can be used in practice.
- **Session creation.** TermService creates the session and tells the provider its number; the
  provider tells the companion. It does so from four callbacks (`NotifySessionId`,
  `ConnectNotify`, `IsUserAllowedToLogon`, `LogonNotify`), and the number can change: Microsoft
  documents that a logon which joins an existing session first gets a temporary session and
  then `NotifySessionId` again with the existing one.
- Before the logon proceeds, TermService asks for the client's data; the provider gets it from
  the companion (`GetRemoteAppSettings`: client info flags, keyboard layout, desktop size) and
  fails the connection if no answer comes within 10 s.
- **Input handles.** For the session's keyboard and mouse the provider opens the machine's
  first keyboard and pointer class devices (`\\.\KeyboardClass0`, `\\.\PointerClass0`) and
  gives those handles to TermService. Upstream ran this on a virtual machine only. What it does
  on a physical machine, and on `nuck10`, which has no keyboard, is not known. Input that the
  client sends does not use these handles; it is injected by the helper in the session.
- **Disconnect and reconnect.** A dropped client is reported to TermService as a broken
  connection; Windows then disconnects the session. Which session a later logon gets is left
  to Windows. The reconnect cookie is not handled anywhere. "Fast reconnect" is off by default
  and its comment says session reattachment is not implemented.
- The provider's debug log (a file, enabled by the install script) holds user names and SIDs.
- One worker thread serves the listener and waits up to 15 s for each connection's
  credentials before taking the next, so one client that never authenticates delays the others.
- No code checks the Windows edition. The Windows Server and Session Host requirement is in the
  READMEs and test scripts only.
- 49 unit tests in the provider and 11 in the messages crate; none covers credentials,
  licensing, the device handles or the class factory.

**The companion** (code):

- **How the screen reaches the client:** a helper process in the session copies the screen
  with GDI `BitBlt`, full frames in memory, compared byte for byte, sent over shared memory to
  the companion, which encodes on the CPU as RemoteFX. No graphics pipeline, no H.264, no GPU,
  no UDP, no auto-detect, no reconnect cookie, one monitor.
- The helper runs as SYSTEM inside the user's session (a token taken from that session's
  `winlogon.exe`) and re-attaches its thread to the input desktop on every tick, which is how it
  follows the lock screen and UAC. **Input** is `SendInput` from that helper. Ctrl+Alt+Del uses
  an undocumented function in `wmsgapi.dll`, which takes a session number.
- It is not a Windows service; a scheduled task starts it as SYSTEM.
- **Sound:** nothing is captured. The client's `rdpsnd` channel is passed through to Windows'
  own sound redirection. Whether sound then plays in a client is not tested anywhere upstream.
  Its README says TermService does not start drive redirection unless `rdpsnd` is served too.
- **Clipboard:** optional, a second helper as the user, with IronRDP's `WinClipboard`.
- The password is held in a plain `String` for the life of the connection and cloned several
  times. It enables TLS key logging when `SSLKEYLOGFILE` is set.
- The READMEs say to connect with IronRDP's own `ironrdp-agent`, "not `mstsc` or MsRdpEx". No
  code or comment says why.
- The parts that have no equivalent in our server and are fairly self-contained: the control
  plane (listener and connection bookkeeping towards the provider), choosing a token and
  starting a process in a session, and the native channel bridge (`native.rs`).

**The display driver** (code):

- A remote-session indirect display driver: it sets `IDDCX_ADAPTER_FLAGS_REMOTE_SESSION_DRIVER`
  and takes its session from the device's `DEVPKEY_Device_SessionId`. Nobody creates its device
  by hand: TermService creates one per session from the hardware id the provider returns
  (`IronRdpIdd`); the package only has to be in the driver store (`pnputil /add-driver`).
- **It does not give the frames to anyone.** Its swap chain thread acquires and releases each
  buffer; the only use of the pixels is an optional diagnostic BMP dump. The session's picture
  reaches the client only because a helper captures the session's screen.
- One monitor, no EDID, no hardware cursor, no HDR. Modes up to 3840 x 2160, plus the size the
  companion asks for in a file under `C:\ProgramData\IronRDPDisplay`, at most 3840 x 2400. The
  file is named by session number, so it can be written only once the session exists; until
  the driver finds it (it looks every 250 ms) the display is 1024 x 768.
- The bindings to IddCx and WDF are written by hand: structure layouts and function-table
  indices typed in, nothing checked against the Driver Kit's headers at build time. One
  structure (`WDF_TIMER_CONFIG`) looked wrong against the public header; gate 2 compared it
  with the Driver Kit's header and it matches. The others are not compared yet. The build patches a version field inside a copy of the Driver
  Kit's `WdfDriverStubUm.lib`.
- No panic is caught in its callbacks; a panic ends that session's driver host process.
- Its log file is always on and has no size limit; a failing display update adds lines every
  250 ms.
- **x64 only as shipped:** the INF lists `NTamd64` only and the catalog is made for x64 only.
  The build script knows the ARM64 library folders.
- Signed with public test certificates by upstream's scripts; a separate script turns
  test-signing mode on and another reboots. Nothing covers a production signature.
- 11 unit tests (device start-up against fake framework tables); the swap chain, the modes and
  the resize path have none.

**`ironrdp-server`** (code), where it matters here:

- It has a hook for a display chosen per user after authentication (`ConnectionBinder`). A
  server that uses it gets no reconnect cookie: none is sent and every cookie is refused.
- A valid reconnect cookie skips the credential validator. Our plan 5 server makes one cookie
  when it starts, for the whole server, and says in a comment why that was safe: only one
  account could authenticate.

### Windows facts

Documented by Microsoft:

- Every protocol provider interface page says "Minimum supported client: None supported,
  minimum supported server: Windows Server 2012". No page says whether a provider works on
  Windows 10/11 client editions or needs the Session Host role.
- A provider is registered with `LoadableProtocol_Object` under the `WinStations` key and is
  created by the Remote Desktop Services service. The order of calls for a new connection, for
  a logon that joins an existing session, and for a disconnect is documented.
- Providers must not call Remote Desktop Services APIs from inside a callback (deadlock).
- `IWRdsWddmIddProps` "allows a custom IDD driver to be loaded in a remote session". GDI remote
  display drivers were removed in Windows 10 2004; a provider with an indirect display driver
  is named as the replacement.
- Remote-session indirect display drivers exist since IddCx 1.4 (Windows 10 1903). The OS
  remote desktop stack creates the device per session and destroys it on disconnect; on
  reconnect a new one starts from scratch. An indirect display driver runs in session 0 in
  `WUDFHost.exe`, usually as LocalService, and receives the desktop as DirectX surfaces with
  dirty rectangles.
- Desktop Duplication of the secure desktop needs a process running as SYSTEM.
- `SendSAS` may be called by a service (or a program with `uiAccess`), only if the "software
  secure attention sequence" policy allows it.
- A driver package needs a signed catalog to be staged. Test-signed packages are documented
  with test-signing mode on, which needs a reboot, shows a "Test Mode" watermark, cannot be
  turned on under Secure Boot, and is among the boot settings BitLocker validates. For
  production: attestation signing (covers user-mode drivers, needs an EV certificate and a
  Hardware Developer Program account) or the full compatibility programme.
- Windows 11's licence allows remote access by one user at a time.

Not documented by Microsoft, shown by gate 2 on `nuck10`:

- TermService on Windows 11 Pro loads a third-party provider and creates a session through it.
- A user-mode driver package signed with our own certificate (in the machine's trusted roots
  and trusted publishers) installs on x64 without test-signing mode. One forum report says it
  fails on ARM64; not tried.
- Desktop Duplication works inside a remote session whose monitor is the IronRDP display, as
  the logged-on user.

Not confirmed (Microsoft is silent; secondary evidence only):

- Whether Desktop Duplication works in such a session as SYSTEM started from session 0, and on
  its logon desktop (task 3, task 7).
- Whether Windows' own sound redirection plays through the provider's `rdpsnd` bridge.
- Whether a logon completes when the provider refuses TermService's `rdpsnd` and drive
  channels.

### `nuck10` (SSH, read-only, 2026-12-13)

Windows 11 Pro 10.0.26300 x64. Secure Boot off, BitLocker off, test-signing off. Listeners:
`Console` and `RDP-Tcp` only; `RDP-Tcp` is itself registered through `LoadableProtocol_Object`,
and Windows' own remote sessions there use a per-session remote indirect display
(`RDPIDD_INDIRECTDISPLAY&SESSIONID_...`). So both mechanisms exist on this edition; what is not
known is whether TermService accepts ours. A Dell monitor is attached. `test` is logged on at
the console. SSH (the OpenSSH service) does not depend on TermService, so it stays available
if TermService is stopped or broken.

The laptop (the build machine, ARM64) has the Windows SDK with `signtool` but no Driver Kit:
no IddCx headers or libraries, no `Inf2Cat`.

## Recommendation

**Build plan 6 on the provider and the driver, with changes, and on our own server in place of
the companion.**

- **Keep the provider** (in the fork, hardened: task 10). It is the only piece that creates a
  real Windows session with a logon, and it implements the documented interfaces. Its `unsafe`
  (COM inside TermService) cannot be avoided. `CLAUDE.md` allows `unsafe` in `rmstsc-platform`
  only and does not yet say anything about fork crates that run inside Windows' own processes;
  the proposal is to leave this code in the fork and say so in `CLAUDE.md` (decision 9).
- **Keep the driver as the session's monitor** (in the fork, small fixes: task 12). From its
  code it does what we need from it: it makes TermService give the session a display at the
  size we ask for. It has not been run by us; gate 2 does that. We do not make it carry frames
  in this plan.
- **Do not use the companion.** Everything it does for the picture is the slow path our plan 5
  server replaced (GDI, CPU, RemoteFX, TCP only, no cookie). Its 7,700-line `main.rs` is not a
  base for 60 frames per second, and improving it in the fork would be one very large change,
  against the rule that fork changes stay small. Our `rmstsc-server` takes its place: it speaks
  the same control pipe (the `ironrdp-wtsprotocol-ipc` crate from the fork, with the small
  changes of task 10) and brings its own capture, encoder, transport and resilience. From the
  companion we take ideas only: how it picks a token, starts a helper in a session and follows
  the input desktop.
- **Build the building blocks first** (stage 1). Everything the sessions need outside
  TermService (a service, agents started in a session as SYSTEM, the link between them, the
  secure desktop) can be built and tried on the console session before the provider is plugged
  in. The first draft made a console product of this stage; the user dropped that (decision 1).

How plan 5's pieces fare:

| Piece of plan 5 | Stage 1 (building blocks, tried on the console) | Stage 2 (Windows session) |
|---|---|---|
| `ironrdp-server` core, TLS, CredSSP, throttle, liveness | Reused, in the service | Reused, in the service |
| Graphics pipeline glue, refinement, rate control, UDP side channel | Reused, in the service | Reused, in the service |
| Desktop Duplication capture, GPU encoder | Reused, in the session's agent, if task 3's check passes | Reused, in the session's agent, if gates 1 and 2 show it works there |
| `SendInput` injection | Reused, in the agent | Reused, in the agent |
| Clipboard (`WinClipboard`) | Reused, in an agent running as the user | Same |
| Sound (WASAPI loopback) | Reused, in the user's agent | Open: loopback, or Windows' own redirection (task 15) |
| "Only the session's user may log on" | Kept for the development switch | Replaced: Windows decides at logon |
| Reconnect cookie, one per server | Replaced: one per logon, tied to its account | Same, valid only within a grace period (task 14) |
| "A second client takes the session over" | Only for the same account | Same |
| Certificate in `%LOCALAPPDATA%` | Moves to the service's data directory | Same |

Main risks, in order:

1. **Windows 11 Pro and third-party providers** (documented for Windows Server only). Gate 2
   showed that it works on `nuck10`'s build. It stays undocumented, so a Windows update can
   take it away.
2. **Capture where the agents run may not work or may be slow.** Three separate unknowns:
   Desktop Duplication on a remote indirect display (gate 1, on Microsoft's driver; gate 2, on
   ours); capture and GPU encode in a process running as SYSTEM that a service started
   (task 3); capture on the Winlogon desktop (task 7, with a slow fallback). If the first
   fails, the fallback is taking frames from the driver, a larger piece of driver work
   ("Later").
3. **A fault in the provider takes down all remote logons** until TermService restarts.
   Task 10 removes the causes found by reading the code; others may exist. SSH stays as the way
   back in on `nuck10`.
4. **Our tests of stage 2 run against a stand-in for TermService** written from reading the
   provider's code. TermService itself is closed. Gate 2 records what really crosses the
   control pipe, and task 11 ends with a hand check against the real thing, but surprises are
   likely between those points.
5. **The driver's hand-written bindings.** A wrong layout is undefined behaviour inside the
   driver host. We change as little as possible there, and check the bindings against the
   Driver Kit's headers once it is installed (gate 2, task 12).
6. **Driver signing for anyone but us.** Our own certificate may be enough for `nuck10`. A
   signature that other machines accept needs an EV certificate and a Microsoft account for
   hardware developers (decision 3). ARM64 hosts may need it even for testing.
7. **The service runs as SYSTEM and listens on the network.** Plan 5's server ran as an
   ordinary user. A flaw in the RDP-facing code is now worth more to an attacker. It stays on
   private networks by default, and gets its own review before any other use.

Alternatives, for the user to choose between (decision 1):

- **A. Recommended: stage 1, then stage 2** as above. **Chosen, without the console product**
  (tasks 6 and 9 dropped).
- **B. Stage 1 only.** No provider, no driver, no TermService risk, no signing. Gives the logon
  screen, lock screen, UAC, start at boot. Does not give a session per user or a virtual
  display: it is always the console, and a person at the machine's monitor sees everything.
- **C. Stage 2 only, on the upstream stack improved in place.** Closest to the roadmap's
  wording and fastest to a first session, but every performance and resilience feature of
  plan 5 would have to be rebuilt inside the companion in the fork. Not recommended.
- **D. Frames from the driver instead of capture in the session.** The way Windows' own stack
  works: no capture helper, no secure-desktop handling. It needs substantial new `unsafe` code
  in the driver and texture sharing out of the driver host. Kept as the fallback for risk 2.

## The design

### Processes

```
session 0   rmstsc-server (service, SYSTEM)
              RDP: TLS, CredSSP, graphics pipeline, UDP, cookie, liveness, rate control
              one agent link per session it serves
              stage 2: control pipe to the provider inside TermService
                 |                              |
session N   screen agent (SYSTEM)          user agent (the logged-on user)
              capture, encode, input         clipboard, sound
```

- One program, `rmstsc-server.exe`. Run by the service manager it is the service; started by
  the service with a hidden `agent` subcommand it is an agent. The plan 5 way (started by hand
  in a desktop session) keeps working unchanged and stays the default without a subcommand.
- The **screen agent** runs as SYSTEM in the session it serves, because only SYSTEM can attach
  to the Winlogon desktop (logon screen, lock screen, UAC). It captures, encodes and injects
  input. It creates no window (a thread that owns a window cannot change desktops). It is
  started when a client's session starts and stopped when it ends.
- The **user agent** runs as the logged-on user and exists only while someone is logged on. It
  holds the clipboard (file copies then happen with the user's rights, not SYSTEM's) and
  captures sound.
- The RDP connection lives in the service for its whole life. In stage 2 it must: the
  connection exists, and CredSSP has run, before Windows has a session for it.
- One client at a time, as in plan 5.

### The agent link

The service's core already reaches the machine through interfaces: `ScreenAccess` and
`ScreenSource`, `ScreenEncoder`, `InputSink`, `ClipboardAccess`, `SoundAccess`. Plan 6 adds one
more implementation of each: one that forwards over a link to an agent, which holds the real
ones from plan 5. The pipeline glue's decisions (when a frame is taken, at what quality) stay
in the service; the capture loop needs the changes listed in task 4.

- The picture stays on the agent's GPU. The agent captures and encodes; what crosses the link
  is the frame's description (changed rectangles, pointer), then the encoded H.264 the service
  asked for at a given quality step, or the pixels of changed rectangles for a client without
  H.264.
- The link is **not one question at a time.** Waiting for the next frame can take 100 ms, and
  a key stroke must not wait behind it. Input goes one way on its own channel and is never
  answered; frame requests and their answers are matched by number, so other messages pass
  while one waits. The display's size is kept by the service from the last event, so asking
  for it never blocks the RDP server's thread.
- Transport: named pipes created by the service, one set per agent. The screen agent's pipes
  admit SYSTEM only; the user agent's admit SYSTEM and that user's SID. Each side checks the
  other end's process (the agent checks that the pipe's server is the service that started it;
  the service checks the client's process id and session). Remote clients are rejected.
- Messages are length-prefixed and bounded in size; an oversized or malformed message ends the
  link. The user agent's link is a boundary from a user's process into a SYSTEM service and is
  tested with malformed input as such. Nothing on the link is logged beyond message kinds and
  sizes: it carries key strokes and clipboard contents.
- The protocol and the forwarding implementations live in `rmstsc-server` and work over any
  byte stream, so they are tested on every OS with an in-memory stream. Pipes, tokens and
  process start are in `rmstsc-platform`.
- If an agent dies the client keeps its last picture, the service starts a new agent and sends
  a key frame. Input is not queued for a dead agent beyond a small bound; held keys are
  released by the new agent's start.

### Stage 1: the building blocks, tried on the console

There is no console product. For development only, `rmstsc-server service` has a hidden switch
that makes it serve the session attached to the console, with plan 5's rule unchanged: only
the account logged on there may connect (`Authentication::SessionUser`), so a connection can
only show that account its own desktop. With it, tasks 3, 4, 5, 7 and 8 are tried on `nuck10`
before the provider is plugged in. The switch is not documented for users and is not the
default; the rules a console product would need (other accounts, lock first) are not built.

### Stage 2: Windows sessions

- Our listener is registered as `RMSTSC-Tcp`, a clone of `RDP-Tcp` with the provider's CLSID,
  on the service's port (decision 6). The TCP and UDP sockets belong to our service, not to TermService.
- **A logon.** The service accepts the connection, does TLS and CredSSP, and tells the
  provider "incoming connection". When TermService asks, the service answers with the client's
  data (flags, keyboard layout, desktop size) and gives the provider the credentials. After
  task 10 the provider fetches them once; the service wipes its copy when it has handed them
  over.
- **The session.** TermService creates a session (or picks the user's disconnected one) and the
  provider names it to the service, possibly several times and with a different number the
  second time. The service follows the latest: it writes the display's size file for that
  session and starts the screen agent there; if the number changes, the agent in the old
  session is ended and one is started in the new session, with a key frame. The display starts
  at 1024 x 768 and changes to the requested size once the driver reads the file; the client
  is reactivated at the new size, as for any mode change in plan 5.
- **A dropped link.** When the service notices the drop (up to about 15 s after it, as in
  plan 5) it does not report the connection as broken at once. For a grace period
  (decision 5) the Windows session stays attached and the agent stays up; a client that
  returns with the reconnect cookie is joined to it without Windows taking part. The client's
  CredSSP still runs on the new connection; what the cookie saves is the new logon in
  Windows. After the grace period the service reports the connection broken, Windows
  disconnects the session (it keeps running), and the cookie is refused. The client then logs
  on with its password once, as after a server restart in plan 5, and Windows is expected to
  return the user to their disconnected session.
- **The cookie's rules.** A new cookie is made for each logon and is tied to the
  account that logged on. It is cleared when the grace period ends, when the session ends, and
  whenever another account authenticates. `ironrdp-server`'s per-user display hook
  (`ConnectionBinder`) is not used, because it turns the cookie off; the display instead waits
  inside our own display implementation until the session is named. If `ironrdp-server` cannot
  be given a cookie per logon or cannot tell us which account a cookie belongs to, that is a
  small fork change, made as part of task 14.
- A wrong password is refused by CredSSP in the service, before TermService hears of the
  connection, and counts against the plan 5 throttle. Nothing retries it.

### Where code lives

| What | Where | Why |
|---|---|---|
| Agent link protocol, forwarding implementations, service logic, control-plane logic | `rmstsc-server` | OS-agnostic, no OS types, tested on Linux too |
| Service manager glue, sessions, tokens, starting a process in a session, pipes and their access lists, input desktop, Ctrl+Alt+Del, registry for install | `rmstsc-platform` (`service`, `session`, `pipe`, `install` modules, Windows implementations, "not supported" elsewhere) | The only crate of ours with `unsafe` |
| Provider DLL, display driver, control pipe messages | The fork (`server/termsrv`) | IronRDP's code; see decision 9 |
| Building, signing and installing the provider and driver | `justfile` recipes and `rmstsc-server install` | Upstream's PowerShell deployment scripts are not used |

The provider DLL and the driver are built in the local clone of the fork
(`C:\source\projects\Iron-rdp` on the laptop; the recipes take the path from a variable),
checked out at the commit the workspace pins, so the DLL, the driver and the
`ironrdp-wtsprotocol-ipc` crate our server links always come from the same commit.

## Global constraints

- The rules of plans 1 to 5 hold. A password never reaches arguments, logs, metrics or debug
  output.
- In stage 2 the service gives the delegated password to the provider, and so to TermService
  and Winlogon. That is new and needs the user's yes and a sentence in `CLAUDE.md`
  (decision 9). Limits of what we can promise: our own copy is held in a type that is wiped on
  drop and has no `Debug` output, and the buffer we serialize it into is wiped after the
  write; the copy `ironrdp-server` holds from CredSSP is an ordinary `String` we do not
  control, and the provider's copy is wiped only after task 10.
- A wrong password is never retried, by the client or by any part of the server.
- The reconnect cookie stays inside IronRDP and is never logged or stored.
- `unsafe` in our workspace only in `rmstsc-platform`, each block with a `// SAFETY:` comment
  and a test. New or changed `unsafe` in the fork's provider and driver follows the same rule
  even though upstream's existing blocks do not all have comments.
- `rmstsc-server` names no OS types. The workspace builds and passes its tests on Windows and
  Linux; what cannot work on Linux returns "not supported".
- Fork changes are made in the local clone, tested there, pushed to `rmstsc/tcp-stream-hook`,
  then pinned here by commit. Each is one small commit that could be proposed upstream. Nothing
  is pushed to the fork's `master` and no pull request is opened against Devolutions without
  the user's yes.
- Tests first; no test weakened. No new CI jobs. Coding is done by Opus agents; every brief
  repeats these constraints.
- **Safety of `nuck10`.** Before any step that touches TermService, the driver store or boot
  settings: confirm SSH works, export the `WinStations` key and the list of driver packages,
  and have the undo commands written down. `RDP-Tcp` and port 3389 are never named in a
  command that writes. After every such step, confirm SSH and a logon through 3389 still work.
  A reboot of `nuck10` is announced to the user first. If SSH itself stopped working, someone
  would have to go to the machine with a keyboard.
- No hand check sends keys system-wide (see `CLAUDE.md`).

## Stage 0: gates

### Task 1: Gate: our server inside a Windows remote session

**Touches:** nothing in the repository unless a fault is found. `nuck10` by hand; nothing
installed.

The question: does plan 5's capture and encode path work, as an ordinary user, in a session
whose monitor is a remote indirect display? Windows' own remote sessions on `nuck10` are such
sessions (on Microsoft's driver), so this much can be answered today. It does not answer
capture as SYSTEM (task 3) or on our driver (gate 2).

- [ ] Note the state of plan 5's set-up first (`test` at the console, its scheduled task).
  Logging `test` on through 3389 takes that session away from the console; afterwards it is put
  back with `tscon` as `docs/reference.md` describes, and the task started again.
- [ ] Log on to `nuck10` as `test` through Windows' own Remote Desktop (3389) with `rmstsc-gui`
  and keep that session connected.
- [ ] Start the existing `rmstsc-server.exe` inside that session on a free port (a one-off
  scheduled task with `/it`, as in the memory note on `nuck10`), with its output to a file.
  Plan 5 recorded "started inside an RDP session it exited with code 1, cause not looked at":
  find the cause from its output.
- [ ] If it runs: connect a second `rmstsc-gui` to it and record whether the screen is captured
  (Desktop Duplication), whether the pointer's shape and position are reported, which encoder
  is used (Intel Quick Sync with GPU input or not), frames per second while text scrolls,
  whether input acts, whether the clipboard and sound work, and which adapter the session's
  display is on.
- [ ] If Desktop Duplication is refused there: record the error, and try the same after
  reconnecting (the remote display is created anew on each connect).

**Failing test first:** none; this is a measurement. If the cause of the exit is a bug in our
server (for example the interactive-session check), the fix gets a test before it.

**Done:** a section "Plan 6, gate 1" in `docs/verification.md` with the results.

### Task 2: Gate: the upstream stack, unmodified, on Windows 11 Pro

**Touches:** nothing in the repository. The fork clone is built, not changed. On `nuck10`: a
new listener, a driver package, two certificates, possibly test-signing mode and a reboot.
**Needs decisions 2, 3 and 7 first.**

The questions: do the four crates build with our toolchain; does TermService on Windows 11 Pro
load a third-party provider; does a logon through it create a session; does the driver load
and give the session a display; does the driver package install without test-signing mode;
what really crosses the control pipe.

- [ ] On the laptop: install the Windows Driver Kit that matches the SDK (10.0.26100). Build in
  the fork clone at the pinned commit, for `x86_64-pc-windows-msvc`: `ironrdp-termsrv`,
  `ironrdp-wtsprotocol-provider`, and `ironrdp-idd` with `IRONRDP_IDD_LINK=1`. Record whether
  each builds with our toolchain (1.100.1), and the same for `aarch64-pc-windows-msvc`. Run
  the fork's unit tests for the four crates.
- [ ] With the Driver Kit present, compare the driver's hand-written structures and table
  indices with the headers (`iddcx.h`, `wdftimer.h`, `wdffuncenum.h`), starting with
  `WDF_TIMER_CONFIG`. Record every mismatch; do not fix here (task 12). A mismatch that makes
  loading the driver unsafe stops the gate until task 12's fix exists.
- [ ] Make a code-signing certificate of our own on the laptop (self-signed; the private key
  never leaves the laptop). Make the catalog with `Inf2Cat`, sign the driver DLL and the
  catalog with `signtool`. Upstream's signing script and its downloaded test certificates are
  not used.
- [ ] On `nuck10`, over SSH: export the `WinStations` key and `pnputil /enum-drivers`; put the
  public certificate into the machine's trusted roots and trusted publishers; try
  `pnputil /add-driver` **without** test-signing mode. Only if Windows refuses the package:
  `bcdedit /set testsigning on`, reboot (announced), try again. Record which was needed.
- [ ] Register the provider by hand as listener `IRDP-Tcp` on port 4489 with the registry
  values upstream's script writes (never with the script's `-ListenerName RDP-Tcp`), start the
  companion as SYSTEM with its log at debug level (it logs every control-pipe command by kind;
  none carries a password), restart TermService (this ends any session on 3389; announced).
- [ ] Connect with `rmstsc-gui` (`--no-udp --no-h264`, since the companion has neither) and
  with mstsc, as `test`. Record:
  - whether a session is created, what `query session` shows, whether the console session is
    disconnected by it, whether the driver's device appears, whether a picture arrives, input;
  - the order of control-pipe commands, and every session number named, for: a first logon; a
    disconnect and a new logon (same session or new); a logoff; a second logon by another
    account while the first is connected;
  - what the keyboard and mouse handles do on this machine (does the logon proceed; does
    anything odd happen to the physical console's input);
  - what a logon that Windows refuses after CredSSP looks like (an account without the right
    to log on remotely);
  - inside the session the provider made: start plan 5's server as in gate 1 and record
    capture, pointer, encoder and frames per second on our driver;
  - whether `SendSAS` called from a SYSTEM process reaches that session (with a small probe
    built for the gate, not kept), or only the console;
  - the TermService trace (`logman` with its provider GUID) if it refuses anything.
- [ ] Undo: unregister the listener and the CLSID, remove the driver package
  (`pnputil /delete-driver ... /uninstall`), remove the certificates, stop the companion, turn
  test-signing off again if it was turned on (unless decision 3 keeps it on), restart
  TermService. Confirm 3389 and SSH, and that the registry export matches the one taken first.

**Failing test first:** none; a measurement.

**Result (2026-12-13):** run and passed; see "Gate 2: results" at the top and
`docs/verification.md`. Not done from the list above: mstsc, a second account, a refused logon,
the keyboard and mouse handles with real input, `SendSAS`, the TermService trace, the ARM64
build, the fork's unit tests, the structures other than `WDF_TIMER_CONFIG`. They move to the
hand check at the end of task 11.

**Done:** a section "Plan 6, gate 2" in `docs/verification.md`: every answer above, with the
commands used. Decision point for the user: stage 2 on `nuck10` as planned; or, if Windows 11
Pro refuses, stage 1 only or a Windows Server machine for stage 2. Tasks 10 to 16 are revised
against what the gate recorded before any of them starts.

## Stage 1: the service and its agents (building blocks)

### Task 3: Sessions, tokens, pipes (platform), and capture as SYSTEM

**Crate:** `rmstsc-platform`: `session.rs`, `pipe.rs` with `windows/session.rs`,
`windows/pipe.rs`; "not supported" on other systems. `justfile`.

- [ ] `session`: the console's session id; a session's state and user (SID and name, for
  messages); whether it is locked; a stream of session changes for a service (logon, logoff,
  console connect and disconnect, lock, unlock); whether the calling process is a service in
  session 0; lock a session's workstation.
- [ ] `session::launch`: start a program in a given session, either as SYSTEM (the service's
  token duplicated with the session id set; needs the privilege only SYSTEM has) or as the
  session's logged-on user (`WTSQueryUserToken`, which also needs SYSTEM), on a named desktop,
  with an environment built for that token and nothing inherited from the service's (no
  handles, no variables). Returns a handle that tells when the process ended and ends it on
  drop. `LogonUserW` is not used; no password is involved.
- [ ] `pipe`: a named pipe server with an explicit access list (a list of SIDs), remote
  clients rejected, either a single instance (agent links) or many (the control pipe of
  task 11); the client's process id and session; on the client side, the server's process id.
  Both ends as blocking `Read + Write` (the link runs on threads).
- [ ] `session::desktop`: attach the calling thread to the desktop that currently takes input,
  and say which it is (the user's desktop, or the secure one).
- [ ] `just system-test`: runs the tests marked for SYSTEM on `nuck10` through a one-off
  scheduled task that runs as SYSTEM (so in session 0, where the service will be), started
  over SSH, with the output copied back. No new tool is installed. This is how every test that
  needs SYSTEM is run from here on; such tests are `#[ignore]` under `just test`.

**Failing tests first:**

- `a_pipe_admits_its_listed_account_and_refuses_another`: the access list as built is read
  back from the pipe and compared; a client under a restricted token is refused (the provider's
  tests in the fork show how to make one without another account).
- `the_pipes_ends_name_each_others_process`.
- `a_second_server_for_a_single_instance_name_is_refused`.
- `this_sessions_id_user_and_state_are_reported` (the test's own session).
- Other systems: every function returns "not supported".
- For SYSTEM (`just system-test`): `a_program_started_as_system_lands_in_the_console_session`
  and `a_program_started_as_the_user_runs_as_that_user_and_inherits_nothing`. Both start the
  test binary's own helper mode in `nuck10`'s console session and read back its token, session
  and environment.

**Done:** `just check` (x64 and ARM64) and `just test` pass; `just system-test` passes on
`nuck10`; every `unsafe` block has its comment and is reached by a test. Then, by hand, the
check stage 1 rests on: with a small launcher built from this task's code, start **plan 5's
existing server as SYSTEM in `nuck10`'s console session** and connect to it. Record whether
capture, the GPU encoder and input work from a SYSTEM process a session-0 parent started, on
the user's desktop. If capture or the encoder does not, stage 1 stops here for a redesign with
the user.

### Task 4: The agent link

**Crate:** `rmstsc-server` (new module `link/`: `protocol.rs`, `service_side.rs`,
`agent_side.rs`; changes in `screen.rs`, `gfx.rs`, `h264.rs`). No OS code.

- [ ] A protocol over byte streams: length-prefixed messages with a version handshake and a
  size limit per kind. A request channel whose answers are matched by number (open the screen,
  next event with a timeout, encode the latest picture at a quality step, request a key frame,
  set the motion offset, copy rectangles to memory, cursor state, display power, close) and a
  one-way input channel (input events, release everything held). Answers and events mirror
  `SourceEvent`, `Encoded`, `EncoderDescription`, `CaptureError`.
- [ ] Service side: `LinkedScreen` (`ScreenAccess` and `ScreenSource`), `LinkedEncoder`
  (`ScreenEncoder`), `LinkedInput` (`InputSink`). The output's description is cached from the
  last event, so `primary_output()` and the display's `size()` never wait on the link.
- [ ] The capture loop is changed in these places, and nowhere else:
  - the three calls of `h264::open_encoder` (`screen.rs`, at the stream's start, when the
    capture's device changes, and in `recover_encoder`) ask the source first for an encoder
    that lives with it (a new `ScreenSource` method, default none); the linked source returns
    `LinkedEncoder`. After an encode error over the link the encoder is opened again on the
    agent, never replaced by a local one;
  - where the loop copies pixels for an encoder that does not want GPU pictures
    (`screen.rs`, before `send_changes`), a linked encoder is skipped: it takes neither
    pixels nor a local picture (a new `ScreenEncoder` method says so), and `gfx.rs`'s check
    that a GPU encoder got a picture accepts that case.
- [ ] Agent side: a loop that serves the protocol from a real `ScreenAccess`, the encoder
  `open_encoder` picks, and an `InputSink`.
- [ ] A link that breaks surfaces as `CaptureError::Lost` (retried by the existing loop) and as
  an input error; it never panics and never blocks longer than the request's timeout.

**Failing tests first** (all on in-memory duplex streams, so they run on Linux too):

- `the_pattern_reaches_a_client_through_the_agent_link`: the end-to-end test of plan 5 with the
  test pattern, the pattern behind an agent loop in a thread. Bitmaps and H.264 (OpenH264).
- `no_pixels_cross_the_link_for_h264`: a counting stream shows only encoded frames and
  descriptions.
- `a_key_stroke_arrives_while_a_frame_wait_is_pending`: with the agent holding a "next event"
  request for its full timeout, input reaches the agent's sink within a few milliseconds.
- `a_slow_agent_does_not_stall_the_server`: with the agent not answering, a second client's
  connection attempt and the first client's disconnect are still handled.
- `a_full_acknowledgement_window_stops_encode_requests`.
- `an_encode_error_reopens_the_encoder_on_the_agent_and_no_pixels_cross`.
- `a_broken_link_is_reported_as_lost_and_a_new_agent_gets_a_key_frame`.
- `an_oversized_or_unknown_message_ends_the_link`, `versions_that_differ_are_refused`.
- `input_reaches_the_agents_sink_in_order_and_held_keys_are_released_when_the_link_ends`.

**Done:** `just test` and `just e2e` pass on Windows; the new tests pass on Linux in CI. The
time one frame request adds over a real named pipe (task 3) is measured on the laptop and
recorded; the limit is 0.5 ms at the median for a 30 KB frame.

### Task 5: The service and its install

**Crates:** `rmstsc-server` (`service.rs`, `main.rs`), `rmstsc-platform` (`service.rs`,
`windows/service.rs`, `install.rs`, `windows/install.rs`).

- [ ] Subcommands: `rmstsc-server service` (what the service manager runs), `install` and
  `uninstall` (elevated: register or remove the service, automatic start, restart on failure;
  create the data directory `%ProgramData%\rmstsc-server` readable by SYSTEM and
  Administrators only; add or remove the firewall rules only when asked with a flag),
  `fingerprint`, and the hidden `agent`. Without a subcommand the program is plan 5's server,
  unchanged.
- [ ] The certificate is made in the service's data directory on first start; the fingerprint
  goes to the log and is printed by `rmstsc-server fingerprint`.
- [ ] Logging to a file in the data directory, rotated by size; the same rules as plan 5 (no
  names of failed logons, no input, no clipboard).
- [ ] The service starts a screen agent in a session it is told to serve and links to it
  (which session: the development switch until task 11, then the session the provider names). A stop request from the service manager ends sessions cleanly (held
  keys released, agents ended) within the time the service manager allows.

- [ ] The hidden development switch (see "Stage 1: the building blocks"): the service serves
  the session attached to the console and accepts only the account logged on there
  (`Authentication::SessionUser`, plan 5's rule). It follows the console session when that
  changes (logon, logoff). It is how tasks 5, 7 and 8 are tried before task 11.

**Failing tests first:**

- `the_development_switch_serves_the_console_session_for_its_own_account_only`: fake session
  source and launcher; another account is refused; a session change gives a new agent and a
  key frame.
- `install_and_uninstall_write_and_remove_exactly_their_own_entries`: against a fake registry
  and service manager interface.
- `a_stop_request_releases_held_keys_and_ends_the_agents` (fake launcher, agents as threads).
- `an_agent_that_exits_is_started_again_and_the_client_keeps_its_session`.
- `the_certificate_is_made_once_in_the_data_directory_and_kept`.

**Done:** automated checks pass. By hand on `nuck10`: `install`, the service starts and stops
from the service manager, `uninstall` leaves nothing behind (service list, registry, firewall
compared before and after).

### Task 6: dropped (the console as a product)

Dropped by the user's decision of 2026-12-13: Windows sessions only. The number is kept so the
other tasks' numbers do not change. What it held, and where it went:

- **Serving the console session:** only as the hidden development switch described in "Stage 1:
  the building blocks", built in task 5: the service serves the console session and accepts
  only the account logged on there (plan 5's rule). Failing test first, in task 5:
  `the_development_switch_serves_the_console_session_for_its_own_account_only`.
- **Accounts other than the logged-on one, the lock-first rule, group membership
  (`Authentication::RemoteUsers`):** not built. In a Windows session, Windows decides who may
  log on.
- **A cookie per logon, tied to its account, and takeover only by the same account:** moved to
  task 14, with the fork change to `ironrdp-server` if one is needed.

### Task 7: The secure desktop

**Crates:** `rmstsc-platform` (capture, inject, `session::desktop`, `session::sas`),
`rmstsc-server` (agent side, input mapping).

- [ ] The screen agent follows the input desktop: when capture reports that another desktop
  takes the input (plan 5's `Refusal`), the agent attaches its capture and injection threads
  to the current input desktop and opens capture again. The logon screen, the lock screen, a
  UAC prompt and Ctrl+Alt+Del's screen are then captured and take input.
- [ ] Ctrl+Alt+Del: when the client's keys amount to Ctrl+Alt+Del or Ctrl+Alt+End, the Del or
  End key itself is not injected and the **service** (not the agent: Windows allows only a
  service) calls the documented `SendSAS`. That needs the policy "software secure attention
  sequence" to allow services; `install` sets it and `uninstall` restores the previous value
  (decision 8). The undocumented `wmsgapi.dll` call upstream uses is not taken. For a session
  other than the console (stage 2), what gate 2 found decides how the service reaches it.
- [ ] While the secure desktop is in front the user agent's clipboard and sound are paused.
- [ ] Capture as SYSTEM on the Winlogon desktop uses the same Desktop Duplication path. If
  Windows refuses it there, the fallback for the secure desktop only is a GDI copy sent as
  bitmaps (slow is acceptable for a password prompt); which one is in use goes to the log.

**Failing tests first:**

- `the_agent_reattaches_when_another_desktop_takes_the_input`: agent logic with a fake screen
  that reports the refusal and a fake desktop switch; capture is reopened once, not in a loop.
- `ctrl_alt_end_asks_for_one_attention_sequence_and_the_last_key_is_not_injected`: the input
  mapping, with a fake sink and a fake attention-sequence interface.
- `the_user_agent_is_paused_while_the_secure_desktop_is_in_front`.
- On the real secure desktop nothing can be automated safely: hand checks only.

**Done, by hand on `nuck10`** (the console session of `test`, with the development switch and
the monitor attached so the user can compare): Win+L and unlock typed through the client; a UAC
prompt accepted through the client; Ctrl+Alt+End shows the security screen; frames per second
on the desktop are those of plan 5.

### Task 8: Clipboard and sound through the user agent

**Crate:** `rmstsc-server` (`link/`, `clipboard.rs`, `sound.rs`).

- [ ] The link carries clipboard messages (the same messages `ClipboardAccess` exchanges
  today, files included, with their size limits) and sound packets with their format.
  `LinkedClipboard` and `LinkedSound` on the service side; the agent side serves them from
  plan 5's `MachineClipboard` and loopback capture.
- [ ] The user agent starts when a user is logged on in the served session, a client is
  connected; it ends at logoff, at disconnect, or when the session
  changes. No clipboard or sound exists before a logon.
- [ ] A clipboard share never outlives its user's session: the validity flag of plan 5 is kept
  across the link, and a new user's agent starts with an empty offer.

**Failing tests first:**

- `text_images_and_files_are_copied_both_ways_through_the_user_agent` (fakes on both ends, as
  plan 5's clipboard test).
- `nothing_of_one_users_clipboard_reaches_the_next_user`: logoff and another logon during one
  client session.
- `sound_reaches_the_client_through_the_user_agent_and_stops_at_logoff`.
- `no_user_agent_runs_before_a_logon_or_without_a_client`.
- `malformed_messages_from_the_user_agent_end_its_link_and_nothing_else`: truncated, oversized
  and out-of-order messages; the client's session and the screen agent go on.

**Done:** automated checks pass; by hand on `nuck10`: text, an image and a file both ways, a
sound played on `nuck10` heard on the laptop.

### Task 9: dropped (stage 1 verification and docs)

Dropped with task 6: there is no console product to verify or document. Its measurements
(frames per second, encode time, round trip, the link's added delay) and the hand checks plan
5 put off are done in a Windows session in task 16. The building blocks are merged with the
session work, not on their own.

## Stage 2: real Windows sessions

Starts only after gate 2 has shown a session on the chosen test machine, after tasks 10 to 16
have been revised against what gate 2 recorded, and after the user's go-ahead at that point.

### Task 10: Harden the provider (fork)

**Fork change.** `server/termsrv/crates/ironrdp-wtsprotocol-provider`,
`ironrdp-wtsprotocol-ipc`. Each item is its own commit with its own test, pushed to
`rmstsc/tcp-stream-hook`.

- [ ] **No panic leaves a COM method.** Every method of every implemented interface, and
  `DllGetClassObject`, runs its body inside a guard that turns a panic into `E_UNEXPECTED` and
  a log line. Test first: a provider built for the test with a method that panics returns
  `E_UNEXPECTED` to the caller and the process lives.
- [ ] **Credentials are fetched once.** The listener's thread keeps what its first fetch
  returned and hands it to the connection object, which no longer asks again. Test first:
  with a control-pipe server that answers the credentials request once and then "none", the
  connection's `GetUserCredentials` still returns them.
- [ ] **Credentials are wiped and cannot be printed.** The message that carries the password
  gets a hand-written `Debug` that prints no field; the provider's cached credentials are held
  in a wiped-on-drop type and cleared at `Close`; the temporary UTF-16 copies and the frame
  buffer the message was read into are wiped after use. Tests first: `Debug` of the event
  contains neither the password nor the user name; the cache is empty after `Close`.
- [ ] **The provider checks who serves the control pipe.** It opens the pipe at identification
  level only and accepts it only if the serving process runs as SYSTEM. Test first: a pipe
  served by the test's own (non-SYSTEM) account is refused.
- [ ] **A slow client does not hold up the next.** Waiting for a connection's credentials
  moves off the listener's single worker. Test first: with one connection that never gets
  credentials, a second connection is announced to the callback within a second.
- [ ] **The debug log names no user.** User names, domains and SIDs leave its lines; the log
  stays off unless its variable is set, and our install never sets it. Test first: the lines
  written for a logon contain none of the test's names.
- [ ] **A protocol version in every command** (each command is its own pipe connection), so a
  provider and a service from different commits refuse each other with a clear error.

**Done:** the fork's tests for both crates pass in the clone
(`cargo +1.100.1 test -p ironrdp-wtsprotocol-provider -p ironrdp-wtsprotocol-ipc`); the
commits are pushed; the workspace pin moves in task 11. Each commit is small enough to
propose upstream; whether to propose is the user's call.

### Task 11: The control plane in our service

**Crates:** `rmstsc-server` (`sessions/`: `control.rs`, `handoff.rs`), `rmstsc-platform`
(the pipe from task 3; the process id of the TermService service), workspace `Cargo.toml`
(the pin moves to task 10's commit and `ironrdp-wtsprotocol-ipc` is added as a dependency).

- [ ] The service serves the control pipe, many connections at once, one command each. The
  pipe's access list admits SYSTEM and NetworkService, and every command is refused unless
  the calling process is the one the service manager names as TermService's.
- [ ] Commands served: listener start and stop, wait for incoming, accept, client data
  (`GetRemoteAppSettings`: the client info flags, keyboard layout and desktop size, taken from
  `ironrdp-server`'s connection hook once the client has sent them), credentials, session
  binding, driver loaded, close. Channel requests are refused in this task (task 15).
- [ ] `rmstsc-server service` serves Windows sessions (this becomes what it does by default;
  the development switch for the console stays hidden). An accepted connection that
  passed CredSSP is announced to the provider. The delegated credentials wait in a
  wiped-on-drop holder, are given out once, and are wiped, along with the buffer they were
  written from; a connection whose credentials are not fetched within a bound is closed.
- [ ] Session binding as in the design: the latest session named wins; the size file is
  written for it; the agent moves if the number changes.
- [ ] CredSSP failures never reach the provider; they count in the throttle as in plan 5.
- [ ] A stand-in provider for tests: a client of the control pipe protocol that plays
  TermService's part **in the order gate 2 recorded**, including the temporary session before
  an existing one, repeated bindings, and the client-data request.

**Failing tests first** (stand-in provider, agents as threads, in-memory links):

- `a_logon_is_handed_to_the_provider_once_and_the_password_is_gone_after`: the holder is empty
  after the fetch; a second fetch gets "no credentials"; no log line of the run contains the
  test's password or user name.
- `the_session_the_provider_names_gets_the_agent_and_the_client_gets_its_picture`.
- `when_the_session_changes_the_agent_moves_and_a_key_frame_follows`.
- `the_display_size_is_published_for_the_session_once_it_is_named`.
- `the_clients_data_is_answered_only_after_the_client_sent_it`.
- `a_wrong_password_never_reaches_the_provider_and_is_not_retried`.
- `credentials_nobody_fetches_are_wiped_and_the_connection_closed`.
- `a_caller_that_is_not_termservice_gets_nothing`: with a fake "who is calling" answer.
- `a_provider_of_another_protocol_version_is_refused`.

**Done:** automated checks pass on Windows and Linux (the control plane is OS-agnostic). Then
a hand check on `nuck10` against the real TermService, with the provider (task 10's build) and
the driver (gate 2's package) registered by hand as in gate 2 and removed again after: a logon
as `test` through our service gives a session and a picture; the commands seen match the
stand-in; and whether the logon completes while `rdpsnd` and drive channel requests are
refused. If it does not, task 15's bridge is pulled forward.

### Task 12: The driver package (fork, justfile)

**Fork change.** `server/termsrv/crates/ironrdp-idd`. **Here:** `justfile`,
`docs/reference.md`.

- [ ] Fix what gate 2's comparison with the headers found in the hand-written bindings, each
  with a compile-time size or offset assertion taken from the header.
- [ ] The log is off unless a setting turns it on, and is capped in size. Test first: with the
  setting absent nothing is written; with it on, the file stops growing at the cap.
- [ ] The reachable panics in callbacks (the poisoned-lock `expect`s) become error statuses.
  Test first with the existing fake framework tables.
- [ ] `just driver`: builds the driver for x64 in the fork clone at the pinned commit, makes
  the catalog and signs both with the certificate the user's machine holds (decision 3); the
  private key is never copied to the target. `just provider`: builds the provider DLL the same
  way. Both take the clone's path from a variable and refuse to run if the clone is not at the
  pinned commit.
- [ ] ARM64: add the `NTarm64` section and catalog target and record whether the package
  builds. Loading it on an ARM64 machine is not part of this plan unless the user wants it
  (decision 3 covers what signing that would need).

**Done:** the fork's driver tests pass; `just driver` and `just provider` produce a signed
package and a DLL from a clean clone; the commits are pushed and pinned.

### Task 13: Install, uninstall and recovery for stage 2

**Crates:** `rmstsc-platform` (`install`), `rmstsc-server` (`main.rs`).

- [ ] `rmstsc-server install` adds, to task 5's install: the provider DLL
  in the program's directory and its CLSID; the listener key `RMSTSC-Tcp` cloned from
  `RDP-Tcp` with our values; the driver package (`pnputil /add-driver`); a backup of
  everything it is about to change, written to the data directory first. It refuses to run if
  the listener name is `RDP-Tcp` or `Console`, if the port is 3389 or belongs to another
  listener, or if the backup could not be written. It does not restart TermService; it says
  that a restart is needed and what the restart interrupts, and `--restart-termservice` does
  it.
- [ ] `uninstall` removes exactly what `install` added, in reverse order, and restores the
  backed-up values it changed. It never deletes a key it did not create.
- [ ] `rmstsc-server recover`: removes the listener registration only (so TermService no
  longer loads the provider) without needing the service to work; documented as the first
  thing to run over SSH if remote logons stop working.
- [ ] The service starts before TermService asks for it and survives a TermService restart
  (the control pipe is served again; sessions that ended are cleaned up).

**Failing tests first** (against the fake registry and a fake driver-store interface):

- `install_refuses_the_built_in_listeners_and_their_ports`.
- `uninstall_restores_what_install_changed_and_touches_nothing_else`: a registry snapshot
  before install equals the one after uninstall.
- `recover_removes_only_the_listener_registration`.
- `nothing_is_changed_when_the_backup_cannot_be_written`.

**Done, by hand on `nuck10`:** install; TermService restarted (announced); a logon through
3389 still works; a logon through 3390 as `test` gives `test`'s own Windows session on the
virtual display with our picture path (H.264 from the GPU encoder, UDP); uninstall; 3389 and
SSH still work; the registry export equals the one taken before.

### Task 14: Session lifecycle

**Crates:** `rmstsc-server` (`sessions/`), the fork only if a provider change proves
necessary (then as in task 10, marked).

- [ ] Client leaves on purpose (the client's disconnect): the service reports the connection
  broken at once; Windows disconnects the session and keeps it.
- [ ] Link drops: the grace period (decision 5), counted from the moment the service notices
  the drop. Within it the cookie rejoins the same Windows session and agent, with a key frame
  and held keys released at the drop. After it the connection is reported broken and the
  cookie is cleared; the client logs on once with its password. By hand: confirm it is the
  same Windows session, with the same windows.
- [ ] A new logon by the same account while its connection is live (a client that came back
  before the server noticed the drop): the old connection is replaced, and the provider is
  told of one connection ending and one beginning, in the order gate 2 showed Windows needs.
- [ ] **The cookie and takeover** (moved here from task 6). A new cookie per logon, tied to its
  account, cleared when the grace period ends, when the session ends and when another account
  authenticates. A second client takes over a live connection only as the same account;
  another account is refused while a client is connected, before the provider hears of it. If
  `ironrdp-server` cannot do either (a cookie that can be replaced per logon and reports its
  account; a takeover decision per account), the change is made in the fork as one small commit
  with its test, and pinned. **Fork change, if needed.** Failing tests first:
  `one_accounts_cookie_does_not_join_another_accounts_session`,
  `another_account_cannot_take_over_a_live_connection_and_the_same_account_can`.
- [ ] A logon Windows refuses after CredSSP succeeded (no right to log on remotely, logon
  hours, a disabled account): the client's connection ends with a reason it shows and does not
  retry. What Windows does in that case (an error screen in a temporary session, or a closed
  connection) is taken from gate 2's record.
- [ ] Logoff inside the session ends the client's connection with a disconnect reason the
  client shows as "logged off", not as a dropped link (no reconnect attempt).
- [ ] A TermService restart or a provider that goes away: connections end with a reason; the
  service keeps running and serves the next logon after TermService is back.
- [ ] The session's agent and any user agent end with the session's connection, and none is
  left behind after a logoff.

**Failing tests first** (stand-in provider):

- `a_dropped_link_rejoins_its_session_with_the_cookie_inside_the_grace_period`.
- `after_the_grace_period_the_provider_is_told_and_the_cookie_is_refused`.
- `the_same_account_coming_back_early_replaces_its_connection`.
- `a_logon_windows_refuses_ends_the_connection_and_is_not_retried`.
- `a_logoff_ends_the_connection_with_a_reason_the_client_does_not_retry`.
- `the_service_serves_logons_again_after_the_provider_returns`.
- `no_agent_outlives_its_session`.

**Done:** automated checks pass; the cases above repeated by hand on `nuck10` with
`rmstsc-gui`, with the times recorded (drop to resumed picture inside the grace period; logon
after it).

### Task 15: Sound and clipboard in a Windows session

- [ ] Clipboard: task 8's user agent in the Windows session. Checked by hand, files included.
- [ ] Sound: first find out what the session offers. If the session has a default output
  device and loopback capture works there, task 8's path is used. If the session has no
  device unless Windows' own sound redirection is active, the provider's `rdpsnd` bridge is
  needed: the service then answers the provider's channel request for `RDPSND` and passes the
  channel's bytes between Windows and the client, replacing our own sound channel for that
  session. That second path is designed in detail only if the first does not work, and is
  shown to the user before it is built.

**Failing tests first:** for the first path, task 8's tests already cover it. For the bridge:
`the_sound_channels_bytes_pass_unchanged_both_ways_and_the_pipe_closes_with_the_session`.

**Done:** by hand: text, an image and a file both ways; a sound played in the session heard on
the laptop, with its delay judged against the picture.

### Task 16: Stage 2 verification and docs

- [ ] Measure and record against plan 5's numbers: frames per second with scrolling text,
  encode time, round trip, the link's added delay (taken over from the dropped task 9, with the
  hand checks plan 5 put off: sound delay and a device switch, `--no-gpu-encode`, the UDP
  firewall rule missing, rate control on a congested link).
- [ ] On `nuck10`, with `rmstsc-gui` and with mstsc: logon from nothing (no one logged on),
  logon to a disconnected session, the lock screen and UAC inside the session, frames per
  second and round trip against plan 5's and against Windows' own host on 3389, the info
  panel's rows, UDP in use.
- [ ] The resilience checks of plan 5's list in a Windows session: the network pulled for 10 s
  and 75 s, the client killed, the time the server takes to notice a dead link.
- [ ] A day of ordinary use on `nuck10` through 3390 with 3389 as the comparison, noting
  every stall, TermService event-log entry and driver log line.
- [ ] `docs/reference.md`, `docs/verification.md`, `README.md`, `CLAUDE.md` (crate table, the
  fork's change list, the wording of decision 9, "Easy to get wrong": never name `RDP-Tcp`, a
  provider fault stops all remote logons, SSH is the way back), the roadmap. Wording shown to
  the user first.

**Done:** stage 2 is merged into `master` by pull request after the user's review.

## Open risks

See "Recommendation" for the seven main ones. Further:

- **TermService internals are undocumented where it matters.** The provider relies on
  behaviour found by experiment (an undocumented credential interface, the licence stub,
  private property ids). A Windows update can change any of it; `nuck10` runs an Insider build
  (26300), which will show such changes early but is also not what most machines run.
- **Licensing on client editions.** The provider returns an empty licence. In gate 2
  TermService on Windows 11 Pro accepted it and logged the user on.
- **One session at a time on Windows 11 Pro.** Gate 2: with someone active at the console, a
  logon through our listener stops at Windows' "sign in anyway?" prompt; answered with yes it
  disconnects the console, as Windows' own Remote Desktop does. Unanswered it ends after 30 s.
- **The provider hands TermService the machine's physical keyboard and mouse devices.** Gate 2:
  `nuck10` has no mouse, the provider could not open one, and the logon went on. Input through
  the provider was not tried.
- **The agent link adds a hop** for every frame and key stroke; measured in task 4 against a
  0.5 ms limit.
- **Two programs to keep working.** Plan 5's standalone server (kept for testing) and the
  service share capture, encode and the graphics path; a change for one must not break the
  other, so plan 5's end-to-end tests stay as they are.

## Later

- Frames from the driver's swap chain, shared as GPU textures with the service's encoder: no
  capture in the session, no secure-desktop handling. Needed sooner if capture in the session
  fails.
- Changing the session's display size while connected (the driver supports it; our client
  scales until IronRDP's resize risk in the roadmap is settled).
- Proposing the fork's changes upstream; a production signature for the driver; ARM64 hosts.
- Splitting the RDP-facing part of the service into a process with fewer rights.
- Wiping the credentials `ironrdp-server` itself holds after CredSSP (a fork change).
- Drives, printers and the other channels the provider can bridge.
- A packaged installer (Inno Setup): copies the files and runs `rmstsc-server install`,
  `uninstall` on removal. The careful parts stay in the program.

## Decisions needed before coding starts (the user)

1. **Which alternative.** Decided (2026-12-13): Windows sessions only. The console mode as a
   product is dropped (tasks 6 and 9); plan 5's standalone server stays for testing.
   The list was: A (stage 1, then stage 2; recommended, and more than the roadmap's
   line for plan 6), B (stage 1 only), C (stage 2 only, upstream's stack) or D.
2. **Gate 2 on `nuck10`.** Decided and done (2026-12-13). It restarts TermService (ending any Remote Desktop session there),
   adds a listener, a driver package and two certificates, and may need a reboot. May it be
   done there, and when? `nuck10` has no keyboard: the way back is SSH, which the gate confirms
   before and after each step.
3. **Driver signing.** Gate 2: our own certificate was enough on `nuck10`, without test-signing
   mode, so that part of the question is gone. As asked before the gate: for `nuck10`: a self-signed certificate of ours placed in its trusted
   root and trusted publisher stores (the machine then trusts anything signed with that key,
   which stays on the laptop), and test-signing mode only if Windows refuses the package
   without it (a reboot and a "Test Mode" watermark; Secure Boot and BitLocker are off there,
   so nothing else stands in the way). May test-signing mode stay on for the length of plan 6
   if it is needed? For anyone else's machine a real signature needs an EV certificate and a
   Microsoft hardware developer account: not in this plan unless you say so.
4. **Who may connect in stage 1, and what they see.** No longer needed: there is no console
   product, and in a Windows session Windows decides. The proposal was: members of Administrators or
   Remote Desktop Users; only the logged-on account gets an unlocked desktop, everyone else
   starts at the lock screen (see "Stage 1: the console"). Stricter alternatives:
   Administrators only, or one named account as in plan 5.
5. **The grace period after a dropped link in stage 2.** Proposed 60 s from the moment the
   server notices the drop. For scale: plan 1's 75 s Wi-Fi drop on the real host reconnected
   16.8 s after the radio returned, about 90 s after it went (`docs/verification.md`), which
   60 s does not cover and 120 s would. Longer means a session stays attached and unwatched
   longer.
6. **The port.** The mode is settled (Windows sessions). Plan 5's standalone server keeps 3390
   on `nuck10` for testing, so the service needs another port while both run. Proposed: 3391
   for the service during development, and a decision on the final default (3390 or another)
   before task 16.
7. **Installing the Windows Driver Kit on the laptop.** Decided and done (2026-12-13).
8. **The secure attention sequence policy.** For Ctrl+Alt+Del through the client, `install`
   would set Windows' policy that lets services generate it. Without it the logon screen still
   works on machines that do not require Ctrl+Alt+Del to log on.
9. **Two rules for `CLAUDE.md`.** (a) In stage 2 the server gives the user's plaintext
   password to TermService, because the documented interface takes it that way; it stays out
   of logs, arguments and files as before. (b) `unsafe` code of the fork (provider and driver,
   about 560 blocks, not all with safety comments) will run inside TermService and a driver
   host; our rule so far names one platform crate only. Proposed: the fork's `server/termsrv`
   is a second named exception, and what we change or add there follows our rule.
10. **The plan 5 set-up on `nuck10`** (the `test` console session and its scheduled task):
    decided with decision 1: it stays, for testing and comparison.

## Open questions

- Answered by gate 2: no Windows Server machine is needed (the user has none).
- Should the fork's changes of tasks 10 and 12 be proposed to Devolutions as they are made, or
  kept in the fork for now?
- Does the driver matter on ARM64 hosts for you soon? It changes how early signing has to be
  solved.
- Must mstsc work against stage 2 from the start (upstream warns against it without saying
  why), or is our own client enough for the first version?
