# Own Transport Implementation Plan (plan 7)

> **Status: approved (the user, 2026-12-15: "approve as recommended, start with the gate").**
> All nine decisions at the end are taken as recommended. The first piece of work is the gate
> that tries `quinn` in our build. An independent review of the draft was made on 2026-12-15
> and its findings are worked in.

**Goal:** between our client and our server the session runs inside one QUIC connection. A
change of network (Wi-Fi to cable, a new address, a drop shorter than the session's limit)
pauses the picture and resumes it, without a reconnect and without a logon. A key press is
never held up by a paste, a file or the picture. The server sends as much picture as the link
carries and, after a stall, one fresh frame instead of the backlog. When UDP is blocked the
client connects as it does today, by RDP over TCP, and every rule of plans 1 to 6 still holds.

The work is in three parts, each of which leaves working software:

1. **The session inside QUIC** (stage 0 and stage 1 below). The whole RDP connection, unchanged, runs
   through one reliable QUIC stream instead of a TCP socket. This alone gives the pause and
   resume, the fallback, and one encrypted connection with one round-trip figure.
2. **Input and picture beside RDP** (stage 2). Input gets a stream of its own, each
   picture frame a stream of its own, the encoder follows the connection's congestion state,
   and a stall is answered with a fresh frame.
3. **Windows sessions and the hand checks** (stage 3).

A fourth part, picture as unreliable datagrams with error correction (the conditional task at
the end), is built only if the measurement under loss that closes stage 2 calls for it
(decision 2).

## In scope

- A QUIC listener in `rmstsc-server` (standalone and service) and a QUIC connector in the
  client, on `quinn`.
- Two small fork changes: the client can run a session over a stream the embedder supplies,
  and the server tells the embedder which of its connections a logon belongs to.
- UDP faults in `rmstsc-chaos` (loss, delay, a rate limit, silence, a changed address).
- Pause and resume in the supervisor, the window and the headless client's metrics.
- Input and H.264 frames outside the RDP stream; rate control from the congestion state.
- The install's firewall rule for the new port; documentation.

## Out of scope

- Sound outside RDP. It stays on RDP's sound channel inside the reliable stream. It is 16-bit
  PCM at 48 kHz (`crates/rmstsc-server/src/sound.rs`): 10 ms of it is 1,920 bytes, more than
  one datagram holds, so sending it as datagrams needs a codec first (see "Later").
- Clipboard and files outside RDP. They stay on RDP's clipboard channel.
- AV1 and HEVC (see "AV1").
- Connections through NAT (ICE, STUN, a relay). The client still needs to reach the server's
  address.
- Removing RDP's own TLS inside the QUIC stream (see "Later").
- mstsc and other RDP clients: they keep TCP and RDP's UDP side channel, unchanged.
- More than one client at a time, as before.

## Facts checked while writing this plan (2026-12-15)

Sources: this repository at `e539637`; the fork at the pinned commit `1849c7f6`, read with
`git show` (the local clone was brought up to the pin afterwards, on 2026-12-15);
`quinn` 0.11.12 and `quinn-proto` 0.11.19, documentation on docs.rs and the source in the local
cargo registry; web sources for AV1 and error correction. Nothing was built or run.

### The client today

- The supervisor drives an `Engine` (`crates/rmstsc-session/src/engine.rs`): one `start` per
  connection attempt, events back (`Connected`, `ReconnectPrompt`, `Reconnected`, `FrameReady`,
  `CertificateRejected`, `Ended`). `IronRdpEngine` is the only real one; the window and the
  headless client also call it directly for the framebuffer, link statistics, media statistics
  and the UDP state.
- What ends an outage is decided in `rmstsc-resilience`: `ConnectFailure::Auth` always stops
  (`outcome.rs`); one cookie attempt, then a fresh run with the stored password; 20 attempts
  and 300 s per outage; backoff 250 ms to 15 s. `network.rs` polls the route to the server once
  a second and ends a backoff wait when a route appears or the local address changes.
- IronRDP opens the TCP socket itself (`connect_direct` in the fork's
  `crates/ironrdp-client/src/rdp.rs`). Our hook sees the socket (keepalive, statistics) but
  cannot replace it. After TLS the stream is a boxed `AsyncRead + AsyncWrite`, and
  `security_upgrade_and_finalize` is already generic over the stream.
- IronRDP's client reconnects inside one `run()` (the cookie path) and connects again through
  the same function each time.
- The picture reaches the window three ways: CPU pixels through IronRDP's compositor into a
  framebuffer; GPU composition, where IronRDP calls our `GraphicsSink`
  (`rmstsc-session/src/graphics.rs`, implemented by `GpuSink` in `rmstsc-gui/src/compose.rs`);
  and with GPU decode the same sink gets pictures that are shared textures. Only `GpuSink`
  implements the sink; without GPU composition IronRDP's own compositor is used, and that one
  is private to its crate.
- The H.264 decoders are public and take any Annex B access unit
  (`ironrdp_egfx::decode::H264Decoder`, Media Foundation with `PictureOutput::SharedTexture`).
  Our engine already wraps the factory (`TimedDecoder`).
- Input: winit events become fast-path input events, go through the supervisor and are handed
  to IronRDP. Clipboard and sound are IronRDP channel backends.
- Certificates: strict validation against the user's root store, then the pinned or remembered
  SHA-256 of the leaf. A rejected certificate is reported with its details so the window can
  ask.
- `rmstsc-chaos` is a TCP proxy only. One end-to-end test has its own small UDP relay
  (`crates/rmstsc-server/tests/e2e_server.rs`).

### The server today

- One `ironrdp-server` instance on a single-threaded runtime. It already accepts connections
  through its own `ConnectionSource` (`crates/rmstsc-server/src/listen.rs`): the fork's
  `RdpServer::serve` takes any stream that is `AsyncRead + AsyncWrite + Send + Sync + Unpin`,
  with or without a peer address. **No fork change is needed for the server to accept an RDP
  connection from a QUIC stream.** One is needed to know which connection logged on: the
  `tag` an embedder puts on a connection comes back only inside `serve`
  (`AuthenticatedConnection::tag`), not in `ConnectionInfo`, and our hooks match connections
  by peer address (`hooks.rs`, `liveness.rs`). An address is not enough here: TCP and UDP port
  numbers overlap, so another connection from the same address and port number could be taken
  for the one that logged on.
- The server runs `ConnectionPolicy::Preempt`: a second connection is a candidate that must
  finish its logon within 750 ms of the first one closing, an evicted address is ignored for 5
  to 30 s, and every connection handed to IronRDP counts as a failed logon in our throttle
  until it succeeds (`throttle.rs`, three free failures). **So the client must not open a
  spare connection of either kind.**
- The frame pipeline: `capture_loop` (`screen.rs`) takes changed areas, `H264Stream::send`
  (`gfx.rs`) encodes and hands IronRDP an AVC420 access unit with its regions (rectangle, QP,
  quality) and a timestamp. At that point (`gfx.rs`, about lines 395 to 412) the frame and all
  its metadata are plain values. In service mode the encoded frame arrives from the screen
  agent over the named pipe (`link`), into the same code.
- Nothing is queued: with IronRDP's acknowledgement window full (3 frames) nothing is captured
  and Windows keeps adding up the changed areas.
- The encoder interface takes a QP per frame and a key-frame request. No bitrate target, no
  long-term reference frames, no slices. Gradual intra refresh was measured unusable on all
  three encoders (`docs/verification.md`, plan 5). A key frame of 2560 x 1600 from Intel Quick
  Sync was 30 to 52 KB.
- The sharp pass (`refine.rs`): areas that stood still for 300 ms are sent again at QP 12 to 18.
- Rate control (`rate.rs`) has one output, a QP offset of 0 to 12 for moving areas, and no
  bandwidth figure while graphics travel over RDP's UDP channel.
- A dead client is noticed after 15 s (TCP keepalive, a stuck write, or a full acknowledgement
  window). In a Windows session the connection is then parked for 60 s (`GRACE_PERIOD`,
  `sessions/handoff.rs`) before Windows is told.
- The certificate is one self-signed RSA-2048 certificate, in the data directory, used for TLS
  and already reused by RDP's UDP channel.
- There is no private channel between our client and server and nothing by which the server
  recognises our client.

### RDP's UDP side channel in the fork

- Reliable mode only. The lossy mode is refused (`UdpFecL` returns `UnsupportedProtocol`,
  forward-error-correction datagrams are rejected).
- NewReno, loss as the only signal, a retransmission timer that never goes below 300 ms, no
  path-MTU discovery, packets of 1,132 to 1,232 bytes.
- Only the graphics channel moves to it. If it dies after the graphics moved, both sides end
  the session; there is no way back to TCP within the session.
- The graphics pipeline assumes reliable, ordered delivery (compression history, surface and
  cache state, the H.264 reference chain).
- A connection is its two addresses. It has no connection identifier, so it cannot survive a
  changed address.

### `quinn`

- 0.11.12 (2026-09-14), MIT or Apache-2.0, needs Rust 1.85 (we pin 1.100.1). It is already in
  our `Cargo.lock`, through `reqwest`, which `ironrdp-client` pulls in; it would become a
  direct dependency.
- TLS is rustls 0.23. The default feature set selects `ring`; `rustls-aws-lc-rs` with
  `default-features = false` selects aws-lc-rs, the provider we already use. Two providers at
  once make rustls panic (`CLAUDE.md`), so the feature set is a gate (task 1).
- A client moves by `Endpoint::rebind(socket)`: every connection of the endpoint switches to
  the new socket, takes a fresh connection identifier and sends a ping; the server validates
  the new path (`ServerConfig::migration`, on by default). There is no multipath.
- Idle timeout 30 s by default, keep-alive off by default; both settable.
- Statistics per path: round trip, lowest round trip, congestion window, packets and bytes
  lost, congestion events, the path's packet size. `Connection::congestion_state().window()`.
  Cubic is the default, NewReno exists, BBR is marked experimental. The window does not grow
  while the application sends less than it allows, and after a long silence it is cut to its
  minimum. There is no figure for bytes in flight.
- 0-RTT data is accepted by default by `quinn`'s convenience constructors, and with both
  `ring` and aws-lc-rs compiled in they pick `ring` (`ring` is already in our lock file under
  `quinn-proto`). Our TLS configurations are therefore built by hand, provider named.
- Stream limits can be raised after the handshake (`set_max_concurrent_uni_streams`); an
  incoming connection can be told to retry, refused or ignored before any state is kept for it
  (`Incoming`). A stream can be used from another thread and runtime than the endpoint's.
- Streams have priorities (`SendStream::set_priority`); streams of equal priority share
  fairly. `Connection::export_keying_material` exists.
- Datagrams: one must fit a packet (1,200 bytes at least, more after path-MTU discovery). When
  the send buffer is full the oldest unsent ones are dropped without notice, and nothing tells
  the sender that a datagram was lost. In `populate_packet` datagrams are written **before**
  stream data, so under congestion datagrams take the room and streams wait.

## Recommendation

### 1. QUIC through `quinn`

The alternatives:

| Choice | For | Against |
|---|---|---|
| **`quinn`** (recommended) | The TLS stack we have (rustls, aws-lc-rs); already compiled into our lock file; migration, streams with priorities, datagrams, statistics; pure Rust; MIT or Apache-2.0 | Version 0.x; BBR experimental; no multipath |
| Improve RDP's UDP channel | No new protocol | Migration is impossible in it (no connection identifier); its lossy mode is unimplemented in the fork; improving its congestion control and timers is writing a transport inside IronRDP that only our two programs would use, carried across every upstream upgrade |
| `quiche` | Mature; an explicit `migrate()` | BoringSSL: a second TLS stack built with cmake and NASM; Windows ARM64 not confirmed |
| `s2n-quic` | Mature | Datagram and client migration support not confirmed from its documentation; no gain over `quinn` for us |
| Our own UDP protocol | Full control | Encryption, loss recovery, congestion control and migration written and audited by us, in a program whose first priority is not dropping connections |

### 2. The session inside the QUIC connection, not beside it

The whole RDP connection (the X.224 negotiation, RDP's TLS, CredSSP, the capability exchange,
clipboard, sound, the reconnect cookie) runs unchanged through the first stream of the QUIC
connection. The alternative, RDP over TCP as today with a QUIC connection beside it for the
picture, was rejected: the TCP connection dies with the old address, so a network change would
still be a reconnect, which is the main thing this plan is for.

What this gives without any further design:

- **The logon and the new connection cannot be separated.** Everything else in the QUIC
  connection is opened only after the RDP logon on its first stream has succeeded; there is no
  token to steal and no second connection to attach.
- **Windows sessions work from the start.** The service sees an RDP connection from another
  kind of stream; the provider, the handoff, the cookie and the agents are untouched.
- **The fallback is the program we have.** If the QUIC handshake does not complete, the same
  RDP connection is made over TCP.

RDP's TLS stays inside the stream, so the reliable stream is encrypted twice. It costs
nothing that matters once the picture has its own streams, and it keeps CredSSP's binding to
the server's key exactly as it is.

### 3. What stays RDP and what is replaced

| Part | Over the own transport |
|---|---|
| Negotiation, RDP's TLS, CredSSP, the account check, the handoff to Windows' Remote Desktop service, the reconnect cookie | RDP, unchanged, in the reliable stream |
| Clipboard and files | RDP's clipboard channel, unchanged |
| Sound | RDP's sound channel, unchanged |
| Pointer shape and position, resize, the end of a session and its reason | RDP, unchanged |
| Graphics set-up (reset, surface, mapping) | RDP's graphics channel, unchanged |
| The TCP socket, its keepalive and statistics | Replaced by the QUIC connection |
| RDP's UDP side channel | Not used on a QUIC connection (it has no purpose there) |
| Keyboard and mouse | Replaced: a stream of their own (task 8) |
| H.264 frames, their acknowledgement and pacing | Replaced: a stream per frame (tasks 9 to 11) |
| Bitmap graphics (a client without H.264, `--no-h264`) | RDP's graphics channel, unchanged |

### 4. Picture: a stream per frame first; datagrams with error correction only if measured

The roadmap's draft says datagrams. This plan recommends against starting there
(**decision 2**).

With an ordinary H.264 chain every frame needs the one before it. A frame the client lacks
must be delivered or replaced; later frames cannot be shown without it. So there are two ways
to survive a lost packet:

- **Send it again** (a QUIC stream does this itself). Cost: about one round trip for the frame
  that lost a packet. At the 3 to 5 ms we aim for, that is well under one frame interval
  (16.7 ms).
- **Send repair data ahead** (forward error correction over datagrams). Cost: nothing in time
  when the loss stays within the repair data, 10 to 30 % more traffic always, and a second
  mechanism for when it does not. It handles random loss well and a burst badly, and Wi-Fi
  loses in bursts.

Asking the encoder to refresh the damaged area is not a third way: the request needs a round
trip to reach the server, the same as sending the packet again, and the answer is larger. It
is the right answer to a different case, a **stall**: when the link was gone for seconds, the
frames encoded before it are worthless. The server then abandons them and sends one key frame
of the screen as it is now (30 to 52 KB measured at 2560 x 1600). Long-term reference frames
would make that frame smaller; they are optional in Windows' encoders and not needed at this
size.

What decides it for `quinn` in particular: a datagram's loss is not reported to the sender, a
full buffer drops datagrams silently, and datagrams go out before stream data, so a burst of
picture would hold up the input stream. With a stream per frame, input has the higher
priority and the frame streams are told to give way.

So: a frame is one unidirectional stream (a header, then the access unit). "Skipping stale
frames" happens where it is free, **before encoding**: nothing is captured while the
connection cannot take a frame, as today, and after a stall the streams still in flight are
reset and replaced by one key frame. Task 12 then measures frames per second and frame delay
under loss at 5 ms and at 50 ms round trip. If the numbers at 50 ms miss the limits given
there, task 15 adds datagrams with Reed-Solomon repair data as a second carrier behind the
same interface; the frame header and the acknowledgements are designed so that it fits.

### 5. Text ends sharp

The sharp pass stays as it is. What is new: the client acknowledges every frame it has
**decoded and shown**, by number, and the server counts an area as sharp only when the sharp
frame covering it is acknowledged. After a stall the key frame is followed by the sharp pass
for the whole screen as after any motion. Delivery is reliable, so there is no state in which
the picture stays soft or damaged without the server knowing.

### 6. What travels where

| Stream | Direction | Priority | Content |
|---|---|---|---|
| Session (bidirectional, the first) | both | normal | The RDP connection: logon, control, clipboard, files, sound, pointer |
| Hello (one each way) | both | high | Version and features, once, after the logon |
| Input | client to server | highest | Keyboard and mouse events, in order |
| Feedback | client to server | high | Frame acknowledgements with timings |
| Frame (one per frame) | server to client | normal | Header and one H.264 access unit |

A key press does not wait behind a paste because it is on another stream with a higher
priority; a lost packet of the paste holds up only the session stream. The picture and the
session stream have the same priority and share fairly, so a large file slows the picture's
bitrate (rate control sees it) but stops neither. Frame streams share fairly among themselves
too: when two frames are in flight the older one can be held up by the newer one's packets,
by at most the time the newer takes to send. On the local network one frame is in flight at a
time. The measurement under loss records it; if it shows, frame streams get falling
priorities. Sound and the pointer share the session
stream with the clipboard; a file is fetched in ranges the pasting program asks for, so they
interleave range by range. On a slow link a large range can still delay sound; that limit is
measured in task 14 and is the reason sound is first under "Later".

Mouse moves are not sent as datagrams: on the input stream a lost packet costs one round trip,
and the client already merges moves that have not been sent yet.

### 7. Congestion drives the encoder

The server keeps its own account of the picture in flight: the bytes of frames the client has
not yet acknowledged (the feedback stream), since `quinn` gives no such figure. From the
connection it reads the congestion window, the smoothed round trip and the loss.

- **Whether to capture.** A frame is taken only when the picture's unacknowledged bytes fit
  the congestion window with room left (proposed: under three quarters of it) and fewer than
  4 frames await the client's acknowledgement. This replaces RDP's window of 3 frames on this
  transport.
- **How coarse.** Window over round trip is a **ceiling, and only while the connection was
  recently held back by its window**. A sender that stays under the window never sees it grow,
  so treating the figure as the link's capacity at all times would hold the rate down for
  good. The rule: when a capture was refused for lack of window in the last second, `rate.rs`
  takes the bytes delivered in that second as its bandwidth figure and raises the QP offset
  for moving areas as it does today for a measured burst; when none was refused for 2 s, the
  offset steps back down, which lets the sender push against the window again.
- **After a pause** the window is at its minimum. The restart frame is sent at motion quality
  whatever the figure says, and the offset starts from zero.

Cubic stays the controller at first; BBR is experimental in `quinn`. Loss on Wi-Fi that is not
congestion will pull the rate down more than needed; the measurement under loss shows by how
much.

### 8. Pause and resume instead of reconnect

- Both sides send a keep-alive every second and allow 75 s without an answer (**decision 3**).
  75 s is what a session survives today without its client: 15 s until the server notices and
  60 s of grace (plan 6, decision 5).
- The client calls the connection **paused** after 3 s without a packet (three keep-alives
  missed, so one lost packet on Wi-Fi shows no card). The window shows a
  card ("Network lost: waiting"), the session's state is kept, and no attempt and no outage is
  counted against the reconnect budgets. No credential is used: **the wrong-password rule is
  not touched**, because nothing logs on.
- When `network.rs` reports a route again or a changed local address, the client binds a new
  socket and rebinds the endpoint. The server validates the new path and the session goes on.
  The server answers a resumed connection with a key frame (section 4).
- If 75 s pass, the connection ends as a lost transport and the existing supervisor takes
  over: cookie once, then the stored password once, with the budgets and the stop rules as
  they are. In a Windows session the server tells Windows at that moment; the 60 s of grace
  are part of the 75 s, not added to them.
- **A server that is gone** (restarted, crashed) would otherwise leave the client waiting 75 s.
  While paused with a route present, the client's QUIC module (not the supervisor: a pause
  happens inside one engine run) tries a fresh QUIC handshake, paced by the backoff rule of
  `rmstsc-resilience`. A handshake carries no credential and, on the server, is not handed to
  IronRDP and counts nothing in the logon throttle until a session stream is opened on it. If
  it completes and the old connection is still silent 2 s later, the old one is closed. IronRDP
  sees a lost transport and reconnects as it does today (cookie first); its request for a
  stream is answered with the connection the probe made.
- The server calls a connection stalled when it has received no packet from the client for
  3 s (its own receive counters; this needs no frame in flight). It then stops encoding and
  **releases every held key and button at once**, where today that happens only when the
  connection ends: a key held when the link went must not repeat in the session for 75 s. It
  keeps the session and its agents. The timers that would end a silent session are owned by
  this rule on a QUIC connection: the 15 s limit on unacknowledged frames in `gfx.rs` and the
  client's `--silence-timeout` do not apply there.
- A connection that returns from a new address is checked against the server's address policy
  again; an address the policy refuses ends it.

### 9. Certificates, encryption and what the new port exposes

- QUIC's TLS 1.3 uses the server's existing certificate and key. The client checks it with the
  same rule as today (root store, then the pinned or remembered fingerprint) and reports a
  rejected one the same way, so the window's question works whichever transport is tried.
  RDP's TLS inside the stream presents the same certificate and is checked as before.
- Application protocol name `rmstsc/1`. No 0-RTT: a logon must never be replayable.
- **Before the logon** a QUIC connection may open exactly one stream and send no datagram;
  anything else closes it. The session stream then goes through the server's existing
  address policy and logon throttle like a TCP connection. The handshake must complete within
  5 s, the session stream must be opened within 5 s of it, and the logon must finish within
  the time a TCP connection gets; a connection that does not is closed, keep-alives or not.
- **Against floods and spoofed addresses:** every new address is made to prove itself with a
  Retry before the server keeps any state or runs a TLS handshake for it (this costs one more
  round trip per connect); connections that have not logged on are limited in all (proposed
  16) and per address (2).
- **What is new for a service running as SYSTEM:** a UDP port on which `quinn-proto` and rustls
  parse packets from anyone who can reach it, before any logon. That is the same kind of
  exposure as the TCP port, where rustls and IronRDP's negotiation parse bytes before a logon,
  with one more library. Both are Rust without `unsafe` in the parsing (`quinn-udp`, the socket
  layer, has `unsafe` system calls). The firewall rule is added only with `install --firewall`,
  for the Domain and Private profiles, like the two existing rules. `--no-own-transport` leaves
  the port closed.
- **Which connection logged on** is known from the tag the server put on it (the second fork
  change), never from its address.
- The reconnect cookie stays inside IronRDP. Nothing of the new protocol is a secret that
  outlives its connection.

### 10. The fallback and how the client chooses

- Per connection attempt the client first tries the QUIC handshake, alone. It carries no
  credential. If it completes within the wait, the session runs inside it. If not, the client
  connects by TCP exactly as today, RDP's UDP side channel included, and a handshake that
  completes late is closed.
- **The wait** is 400 ms for a server that has not answered QUIC in this run of the program,
  and 1.5 s for one that has (a server that spoke QUIC a minute ago most likely still does,
  and landing on TCP there costs a reconnect later).
- **No spare connection is ever opened.** A TCP connection made only to measure or to have
  ready would, on our server, be the live connection that the real one has to preempt, would
  put the client's address into the evicted list and would count as a failed logon.
- **One logon per attempt, always.** The choice is made before the RDP connection starts.
- A certificate the client does not accept is not a failed handshake in this sense: the
  attempt ends there and the certificate is reported, as on TCP today. Nothing falls back to
  TCP because of it and it does not make the fallback sticky.
- After a QUIC handshake that got no answer, the client stays on TCP for that server until the
  route changes or 5 minutes pass, so a network that blocks UDP costs the wait once, not at
  every reconnect.
- A QUIC connection that dies during a session (UDP blocked halfway) ends as a lost transport;
  the reconnect then tries QUIC once and lands on TCP by the rules above.
- `--no-own-transport` on either side turns it off. **Until the measurement under loss has
  passed, the own transport is off by default and asked for with `--own-transport`**
  (decision 5).

### 11. The port

QUIC cannot share the UDP port of RDP's side channel: IronRDP binds that port itself for each
connection, and a QUIC packet cannot be told from an RDP UDP packet by its first bytes.
Proposed (**decision 4**): a port of its own, the RDP port plus 1000 unless `--quic-port` says
otherwise on both sides (4390 for plan 5's server on `nuck10`, 4391 for the service).

### 12. The service and Windows sessions

Built in the shared core, so both ways of running the server get it at once. The work is
tried first on plan 5's standalone server, where the end-to-end tests run in one process, and
on the service in task 13. Nothing in the provider or the driver changes.

### AV1

Evaluated, not planned here.

- **Encoders.** Intel: Arc, and integrated graphics from Meteor Lake on; Tiger Lake to Raptor
  Lake "Iris Xe" decode only, and `nuck10` has Iris Xe. NVIDIA: RTX 40 and later, documented
  through the NVENC interface. Qualcomm: its product pages list AV1 encode for Snapdragon X
  Elite and X2 Elite. AMD: RX 7000 and later.
- **The interface.** Our encoder is a Media Foundation transform. No vendor documents an AV1
  encoder transform; Microsoft documents AV1 encoding only through Direct3D 12 video encode
  (Windows 11 24H2). So AV1 means a second encoder back end, not a setting.
- **Decoders.** The laptop decodes AV1 on the GPU through Media Foundation
  (`docs/verification.md`, inventory).
- **RDP** defines no AV1 or HEVC; it would exist only on the own transport.
- **Why later:** the test server cannot encode it, so nothing could be verified by hand; and
  the gain (about a third fewer bits at the same quality, sharper coloured text only with
  4:4:4, which hardware AV1 encoders mostly lack) is not what stands between us and the goals
  of this plan. The frame header carries a codec number so that it can be added without a new
  protocol version.

## The design

### Processes and threads

```
client                                          server (standalone, or the service in session 0)
  supervisor ── engine                            listener: TCP source + QUIC source ─┐
                 │  IronRDP (its own thread)                                          │
                 │    RDP over stream 0  <══ session stream ══>  ironrdp-server (its thread)
                 │  transport thread                             transport thread
                 │    QUIC endpoint          <── input ────────   → the input sink
                 │    frame reader           <══ frame streams ═  frame carrier ← capture loop
                 │    decoder → GraphicsSink  ── feedback ─────>  → rate control, sharp pass
```

- The QUIC endpoint runs on a thread and runtime of its own on both sides. IronRDP's threads
  are single-threaded and busy with decoding or encoding; acknowledgements must not wait for
  them, or the round trip and the congestion state are wrong.
- One client at a time, as before. A second QUIC connection goes through the same policy as a
  second TCP connection (same account replaces, another account is refused in a Windows
  session).

### The protocol beside RDP

All of it lives in one new OS-agnostic crate, `rmstsc-wire`, used by both sides: message
types, encoding, size limits, the version. No I/O, std only plus `bytes`.

- **Hello** (each way, once, after the logon): protocol version, features (own input, own
  frames, the codecs the client decodes). The session works without any feature: both sides
  then use RDP for everything, inside the stream. A side that does not get the other's hello
  within 5 s does the same.
- **Input** (client to server): the fast-path input events IronRDP already encodes, each with
  a length. The server decodes them with `ironrdp-pdu` and passes them to the handler RDP input
  reaches today. The client sends input on exactly one path per connection: on the input
  stream once both hellos agree on it, on RDP before that; it switches only while no key or
  button is held.
- **Frame** (server to client, a stream each): header (frame number, graphics epoch, codec,
  flags: key frame, sharp, restart; capture time; surface; regions with rectangle, QP and
  quality; the access unit's length), then the access unit. Size limit 32 MiB as on the agent
  link. A reset stream is a frame the server gave up.
- **Feedback** (client to server): per frame its number, when its last byte arrived, how long
  the decode took, whether it was shown or dropped; and "I need a key frame" (a decoder error,
  a new decoder after a device loss).
- **The graphics epoch.** Reset, surface creation and mapping stay in RDP's graphics channel,
  which arrives on another stream than the frames. Both sides count resets; a frame carries
  the count it belongs to. The client holds a frame until RDP's channel has caught up with it
  and drops a frame from an older epoch. The first frame of an epoch is a key frame.
- Malformed or oversized messages end the connection. Nothing of this protocol is logged
  beyond kinds, sizes and frame numbers: the input stream carries key strokes.

### Client

- **Fork (first change):** `ConfigBuilder::with_stream_connector`: an asynchronous callback IronRDP calls
  where it would open the TCP socket. It returns a stream and the local address, or "none"
  (IronRDP then connects by TCP as before). With a supplied stream IronRDP sets up no UDP side
  channel and calls no TCP hook. Called again at every reconnect inside `run()`.
- `rmstsc-session`, new module `quic/`: the endpoint, the race with TCP, the certificate
  verifier, the sticky fallback, pause detection, rebind on a route change, the dead-server
  probe, statistics. The engine's events gain `Paused` and `Resumed`; `SessionEvent` mirrors
  them. `break_connection` closes the QUIC connection.
- **Frames:** a reader takes frame streams as they open, orders them by number, feeds the
  access unit to a decoder from the same factory the engine uses today, and calls the
  connection's `GraphicsSink` (`start_frame`, `avc420`, `end_frame`). The sink is shared
  between IronRDP's adapter (set-up commands) and the reader behind a lock that is held for a
  whole frame, from `start_frame` to `end_frame`, by whichever side draws; the epoch rule
  orders the two.
- **Own frames need the sink.** A client without GPU composition (the CPU path, where IronRDP's
  private compositor draws) does not offer the feature and keeps H.264 in RDP's channel inside
  the stream. The headless client gets a sink that decodes and counts.

### Server

- `rmstsc-server`, new module `quic/`: the endpoint and its limits, the QUIC half of the
  connection source (a boxed stream type for TCP and QUIC), the per-connection state
  (handshake, logon pending, media allowed), the streams.
- The connection source hands IronRDP a QUIC connection only when its session stream has
  been opened, with the peer's address and a tag. **Fork (second change):** `ConnectionInfo`
  carries that tag. When the logon is accepted (the validator, then `on_connection_info`; in
  a Windows session when the handoff is complete), the tag finds the QUIC connection and
  media is allowed.
- **Ending.** When the RDP session ends, the server finishes the session stream and waits,
  for at most 1 s, until the client has acknowledged all of it, then closes the QUIC
  connection with a code that names the reason. The client classifies the end from RDP's own
  last messages as today and, where they did not arrive, from that code; so a logoff is shown
  as a logoff and not retried.
- **A frame carrier** behind one interface in `gfx.rs`: `ready()`, `send(frame)`,
  acknowledgements in, "start over" out. Today's path through IronRDP is one implementation,
  the stream-per-frame path the second. The capture loop asks the carrier instead of IronRDP's
  window. On the own carrier no frame is given to IronRDP's graphics channel, so the two never
  interleave picture data.
- Liveness on a QUIC connection: no TCP keepalive and no guarded stream; the stall rule is
  section 8's. The kill switch closes the QUIC connection.

### Where code lives

| What | Where |
|---|---|
| Messages, limits, version | `rmstsc-wire` (new; std and `bytes`) |
| Client endpoint, choice of transport, pause and resume, frame reader | `rmstsc-session` (`quic/`) |
| Server endpoint, limits, carrier, input stream | `rmstsc-server` (`quic/`, `gfx.rs`, `screen.rs`, `rate.rs`, `listen.rs`) |
| UDP faults | `rmstsc-chaos` |
| Cards, info panel rows | `rmstsc-gui` |
| Flags, metrics | `rmstsc`, `rmstsc-gui`, `rmstsc-server` |
| The stream connector | The fork, `crates/ironrdp-client` |
| The tag in `ConnectionInfo` | The fork, `crates/ironrdp-server` |
| Firewall rule | `rmstsc-server` (`service/install.rs`), `rmstsc-platform` (`install.rs`) |

No OS-specific code and no `unsafe` is planned anywhere.

## Global constraints

- The rules of plans 1 to 6 hold. A wrong password is never retried: no part of this plan may
  cause a second logon for one attempt, and a paused connection never logs on. The password
  reaches no argument, log, metric or debug output. The reconnect cookie stays inside IronRDP.
- No `unsafe` in our crates outside `rmstsc-platform`; this plan adds none there either.
- `rmstsc-server` names no OS types. Everything here builds and passes its tests on Windows
  and Linux.
- IronRDP stays pinned by commit. The fork changes are made in the local clone (first brought
  up to the pinned commit), tested there, pushed, then pinned here; each one small commit that
  could be proposed upstream. Nothing is pushed to the fork's `master` and no pull request is opened
  against Devolutions without the user's yes.
- `quinn`'s TLS configurations are built by hand from rustls configurations with the aws-lc-rs
  provider named and early data off; its convenience constructors are never used.
- New dependencies: `quinn` (direct, `default-features = false`, `rustls-aws-lc-rs` and
  `runtime-tokio`); `bytes` where not already direct. Task 15, if built, adds
  `reed-solomon-simd` (MIT and BSD-3-Clause). Nothing else without asking.
- No code from Sunshine, Moonlight or moonlight-common-c (GPL-3.0) is read for copying or
  linked.
- Tests first; no test weakened. No new CI jobs. Coding is done by Opus agents; every brief
  repeats these constraints.
- Plan 5's and plan 6's end-to-end tests stay as they are and stay green: the TCP path is the
  fallback and must not change.
- On `nuck10`: before the install is changed, SSH is confirmed and the snapshot of plan 6's
  eleven comparisons is taken; `RDP-Tcp` and 3389 are never named in a command that writes.
- No hand check sends keys system-wide.

## Measurable targets

From `docs/verification.md`, with what this plan must reach. "Now" is the measured value.

| What | Now | Target on the own transport |
|---|---|---|
| Link cut for 26 s (firewall rules off on `nuck10`) | Server noticed after 16 s, client rejoined with the cookie 2.4 s after the port was back; one reconnect | No reconnect; the picture moves again within 1 s of the port being back; no logon in Windows' log |
| Wi-Fi off for 30 s | Not measured at 30 s (60 s: back 5.8 s after Wi-Fi returned, one reconnect) | No reconnect; picture within 2 s of the laptop having an address again |
| Wi-Fi to a cable (or back) during a session | A reconnect | No reconnect; stall under 2 s |
| Wi-Fi off for 75 s | Outage 64 s, 16.8 s of it after the radio returned (plan 1; not measured again since plan 4) | With 75 s allowed (decision 3) this drop ends just outside it: one reconnect, within 5 s of the route being back. With 120 s allowed: no reconnect |
| Pause shown after a cut | Client noticed after 24 s (plan 6) and 28 s (plan 1) | Pause card within 4 s |
| Frames per second, console text scrolling, 2560 x 1600 | 60 | 60 |
| Frames per second, full screen of moving text (about 64 KB a frame) | 60 | 60 |
| Round trip shown | UDP: 5.8 to 8.5 ms, lowest 2 to 3 ms | Smoothed 5 ms or less, lowest 3 ms or less |
| Time to connect | Not measured against our server (77 to 129 ms against Windows' own host) | Measured over TCP and inside QUIC on the same day against plan 5's server: QUIC no more than TCP plus 10 ms; with UDP blocked, TCP's time plus the 400 ms wait, once per network |
| A key press while a 20 MB paste runs, link limited to 5 Mbit/s with 10 ms delay each way and a 50 ms queue (chaos) | Not measured | Reaches the server's input sink within 100 ms (the delay, the queue and 30 ms) |
| 1 % loss at 5 ms round trip (chaos), scrolling text | Frame streams (task 12, release build, 800 x 600): 58.8 frames per second; 95th percentile of age 35.7 ms, of added delay 20.7 ms | 57 frames per second or more; 95 % of frames shown within one frame interval plus two round trips of capture |
| 1 % loss at 50 ms round trip (chaos) | Frame streams (task 12): scrolling text 9.0 frames per second, 180 ms added at the 95th percentile; moving pattern 45.2 frames per second, 46.6 ms | Recorded. Under 50 frames per second, or the 95th percentile of added delay over 50 ms, starts the conditional task |

## Stage 0: gates

### Task 1: Gate: `quinn` in our build, on our machines

**Crates:** workspace `Cargo.toml`; a new test file in `rmstsc-session` (`tests/quic_gate.rs`).

- [x] Add `quinn` with `default-features = false`, features `rustls-aws-lc-rs` and
  `runtime-tokio`. `cargo tree -e features -i ring` and `-i rustls` show that no build of ours
  enables `ring` for rustls and that there is one rustls. (`ring` itself is in the lock file
  already; what matters is that no rustls configuration of ours is built from it.)
- [x] `just check` passes for x64 and ARM64.

**Failing tests first** (loopback, no product code):

- `a_handshake_with_the_servers_certificate_and_our_verifier`: a server endpoint with a
  self-signed RSA-2048 certificate made as `certificate.rs` makes it, a client that accepts it
  by fingerprint only; application protocol `rmstsc/1`.
- `no_default_crypto_provider_is_needed`: both configurations are built with the aws-lc-rs
  provider named, in a process where IronRDP's client has also made a TLS connection.
- `a_stream_with_higher_priority_overtakes_busy_ones`: through a relay limited to 5 Mbit/s,
  three streams with 5 MB queued each and then 1 MB on a stream of higher priority: the last
  one is complete before any of the three has delivered 2 MB. With equal priorities the same
  test fails.
- `streams_of_equal_priority_share`: two such streams deliver within a quarter of each other.
- `early_data_is_refused`: a second connection of the same client with a resumed session
  sends nothing before the handshake is complete.
- `a_rebind_to_another_local_address_keeps_the_connection`: client bound to `127.0.0.1`,
  rebound to `127.0.0.2`; a stream written before and read after arrives whole.
- `a_silent_peer_is_kept_for_the_idle_time_and_no_longer`.

**Done:** the tests pass on Windows ARM64, Windows x64 and Linux (CI). The handshake time on
loopback and the idle CPU of a connection with a 1 s keep-alive are recorded in
`docs/verification.md`. **If the provider cannot be made single, or ARM64 does not build, stop
and report**: the alternatives table is then reopened.

Done 2026-12-15 on the laptop (ARM64): passed. Results in `docs/verification.md`, "Plan 7, gate".
`quinn` is a test-only dependency of `rmstsc-session` until the client's connector exists. The
priority test gives the busy streams a head start, because streams of equal priority share
strictly in turn and a newcomer of 1 MB would otherwise finish "first" either way. Open: Windows
x64 and Linux in CI.

### Task 2: UDP faults in the chaos proxy

**Crate:** `rmstsc-chaos` (new module `udp.rs`; `lib.rs` exports).

- [x] `UdpChaos::start(upstream)`: relays datagrams between the client and one upstream
  address; `addr()`. Faults, each settable while running: loss in percent, a burst (drop
  everything for a duration), delay each way, a rate limit with a queue bounded in time (what would wait longer is dropped), silence both
  ways (nothing is forwarded and nothing is closed), and `change_address()`: the relay goes on
  from a new upstream-facing socket, so the server sees the client at a new address.
- [x] Counters: datagrams and bytes each way, dropped.
- [x] The small relay in `e2e_server.rs` is replaced by it.

**Failing tests first:** `loss_drops_the_share_asked_for` (seeded), `delay_is_added_each_way`,
`the_rate_limit_holds_within_a_tenth`, `silence_forwards_nothing_and_closes_nothing`,
`after_a_change_of_address_the_upstream_sees_a_new_source`.

**Done:** `just test` passes on Windows and Linux; the existing UDP end-to-end test passes
through the new relay.

Done 2026-12-15 on the laptop: `rmstsc_chaos::udp::UdpChaos` (also `start_at` for a given port,
`set_seed`, `upstream_facing_addr`, counters by cause). 12 tests of its own, each seen to fail
with the code under it broken; a receive error on a UDP socket (Windows reports a closed peer
port that way) is counted and does not stop the relay. The gate's tests and the seven
end-to-end tests of RDP's UDP channel run through it with their assertions unchanged. Open:
Linux in CI.

## Stage 1: the session inside QUIC

### Task 3: A session over a stream we supply, and the tag of a logon (**changes the fork**)

**Fork:** `crates/ironrdp-client` (`config.rs`, `rdp.rs`), `crates/ironrdp-server`
(`server.rs`). **Here:** the pin in `Cargo.toml`, `CLAUDE.md`'s pin sentence. Two commits.

- [x] `ConfigBuilder::with_stream_connector(connector)`: called where `connect_direct` opens
  the TCP socket, with the destination; returns a boxed stream and the local address to report,
  or none. With a stream: no TCP hook, no UDP side channel, the rest of the connection
  unchanged (RDP's TLS on the stream, CredSSP, redirection refused with a clear error since
  the stream cannot be re-aimed). With none: exactly today's path.
- [x] Called once per connection made inside `run()`, the cookie reconnect included.
- [x] Second commit, server: `ConnectionInfo::tag`, the value the connection's source gave it
  (`IncomingConnection::tag`), 0 as today when none was given.

**Failing tests first** (in the fork, `cargo +1.100.1 test -p ironrdp-client --lib --features rustls`):
`a_session_connects_over_a_supplied_stream` (an in-memory duplex to the fork's test server;
whether the fork has one that takes a duplex is not checked yet, a loopback socket wrapped as
a plain stream serves otherwise),
`none_from_the_connector_connects_by_tcp`, `the_connector_is_asked_again_for_a_reconnect`,
`no_udp_is_offered_on_a_supplied_stream`; for the server
`the_tag_of_the_connection_that_logged_on_is_reported` (two connections from one address,
the second logs on).

**Done:** the fork's tests pass; pushed to the fork's working branch; pinned here; `just check`,
`just test` and `just e2e` unchanged and green.

Done 2026-12-15. Fork commits `8aa1fd0b` (client: `ConfigBuilder::with_stream_connector`,
`SuppliedStream`) and `c3ce5810` (server: `ConnectionInfo::tag`), pushed to
`rmstsc/tcp-stream-hook`; pinned here at `c3ce5810`. A redirection asks the connector again
with the new destination, so the embedder decides. In the fork: client 40 tests, server 40,
the end-to-end suite 779, each new test seen to fail with the code under it broken; clippy
there reports findings only on lines this work did not touch. Here with the new pin: `just
check`, `just test` and `just e2e` (27 and 51) pass. Not covered by a test: the multitransport
flags on the wire for a supplied stream, a connector that returns an error, a real QUIC stream
(the next two pieces of work).

### Task 4: The server listens for QUIC

**Crate:** `rmstsc-server` (new `quic/mod.rs`, `quic/limits.rs`; `listen.rs`, `lib.rs`,
`certificate.rs`, `main.rs`, `service.rs`, `service/install.rs`); `rmstsc-platform`
(`install.rs`, the firewall rule's name and port).

- [x] The endpoint on its own thread, with the server's certificate, `rmstsc/1`, early data
  off (set explicitly), migration on, keep-alive 1 s, idle time 75 s, datagrams off.
- [x] The limits of recommendation 9: Retry for every unvalidated address; connections not
  yet logged on limited in all and per address; 5 s for the handshake, 5 s to open the session
  stream, the logon's own deadline; one stream and nothing else before the logon.
- [x] A connection is handed to IronRDP, and counted by the logon throttle, only when its
  session stream is opened; a handshake that is closed again counts nothing.
- [x] The connection source returns TCP and QUIC connections as one boxed stream type, each
  through the address policy and the logon throttle; cancel safety as the fork's trait demands
  (accepted connections wait in the source's own queue).
- [x] When the logon is accepted the connection with that tag is marked; when the RDP session
  ends, for any reason, the QUIC connection is ended as "Ending" in the design says, and a
  closed QUIC connection ends the RDP session.
- [x] `--quic-port`, `--no-own-transport`; while decision 5 stands, `--own-transport` turns it
  on. `install --firewall` adds `rmstsc-server-QUIC-In` to its record and `uninstall` removes
  exactly it.
- [x] RDP's UDP side channel is not offered on a connection that came by QUIC.

**Failing tests first:**

- `the_pattern_reaches_a_client_through_quic`: plan 5's end-to-end test with the client's
  engine given a connector that opens a QUIC stream (the client side of task 5 is not needed:
  the test supplies the stream). Bitmaps and H.264.
- `a_wrong_password_over_quic_is_refused_once_and_throttled_like_tcp`.
- `a_second_stream_before_the_logon_closes_the_connection`,
  `a_handshake_that_never_finishes_is_dropped_after_five_seconds`,
  `an_address_is_asked_to_prove_itself_before_any_handshake`,
  `the_seventeenth_handshake_at_once_is_refused`.
- `a_quic_connection_is_never_unlocked_by_another_connections_logon`: a TCP session logged
  on, a QUIC connection from the same address with the same port number waiting before its
  logon: it stays locked.
- `a_handshake_without_a_session_stream_counts_no_failed_logon_and_is_closed_after_five_seconds`.
- `a_connection_that_never_finishes_its_logon_is_closed_although_it_sends_keep_alives`.
- `early_data_is_refused_by_the_server`.
- `the_session_ending_closes_the_quic_connection_with_its_reason`, and on the client side
  `a_logoff_over_quic_is_shown_and_not_retried` (the stop reason is the server's, no second
  connect).
- `install_and_uninstall_write_and_remove_the_quic_rule` (fake firewall, plan 6's test style).
- `plain_tcp_clients_are_served_as_before` (the existing tests, untouched, are this).

**Done:** `just check`, `just test`, `just e2e` pass; the new tests pass on Linux in CI.

Done 2026-12-15 on the laptop (ARM64). `rmstsc-server`'s module `quic`: the endpoint on the
thread `rmstsc-quic` with a runtime of its own; QUIC's TLS built by hand in `certificate.rs` from
the server's certificate (TLS 1.3, aws-lc-rs named, `rmstsc/1`, `max_early_data_size = 0`);
migration on, keep-alive 1 s, idle time 75 s, no datagrams, and before the logon room for one
stream more of each kind, which closes the connection (with no room a peer's extra stream would
wait unseen). `QuicLimits`: 5 s, 5 s, a logon within 90 s of the hand-over (IronRDP's 60 s for
negotiation and authentication plus its 30 s for the rest, private constants there), 16 waiting
in all and 2 per address (IPv6 per /64); a Retry for every address not yet validated. The
connection source yields `GuardedStream<Transport>`, an enum of a TCP connection and a QUIC
session stream rather than a box, through the address policy and the throttle as before. Every
connection gets a tag from one count; `Connections` finds the session's kill switch and the
QUIC connection by tag (by address only for tag 0, which this server never gives), and the
hooks let the QUIC connection with the logon's tag go once the cookie and hand-off checks pass.
The ending runs when IronRDP shuts the stream down (it does so after a deliberate end and lets
go of the stream only later) or drops it: finish, at most 1 s for the acknowledgement, then a
close with a `CloseCode`, defined once in `quic/mod.rs` (0 the session ended, 1 to 4 the
service's `EndReason`s, 5 ended by the server, 6 the client stalled, 16 refused, 17 no session
stream, 18 logon timed out, 19 an unexpected stream, 32 the server stopping). A read on a
connection the client closed fails as an end of stream, as TCP's orderly close does, and an
idle time-out as a time-out. A QUIC connection has the kill switch but no bound on a stuck write
(section 8's rule is task 6). Flags `--own-transport`, `--no-own-transport` and `--quic-port` on
plan 5's server and on the service; `install --firewall` adds `rmstsc-server-QUIC-In` (UDP, the
QUIC port, like the other two rules) when the service's options turn the own transport on, and
`uninstall --firewall` removes it by name; `rmstsc-platform` needed no change. `rmstsc-session`
got `IronRdpEngine::new_with_stream_connector`, which the tests use and task 5 will. Tests: 11
end to end in `tests/e2e_quic.rs` (added to `just e2e`) and 11 unit tests; each named test was
seen to fail with the mechanism under it broken (15 breakages, `docs/verification.md`).
Deviations: `a_quic_connection_is_never_unlocked_by_another_connections_logon` is a unit test of
the hooks and `Connections`, since our client's TCP source port cannot be chosen; the counters
of Retries and refusals count datagrams (with the post-quantum key share a client's first flight
is two). Open: the last box. Over QUIC our client asks for no UDP side channel and none is set
up (tested), but the server still advertises it in its connection data, and would set one up
for a client that asked over QUIC: the offer is one setting for the whole server in
`ironrdp-server`, so turning it off per connection needs a small fork change. Linux in CI.

Done 2026-12-16 (the last box): fork commit `41c10bfb`, pushed to `rmstsc/tcp-stream-hook` and
pinned here, adds `IncomingConnection::without_udp`, for which the server neither advertises
multitransport nor sets up a UDP transport, also for a connection that takes a session over; the
connection source marks every QUIC connection. `no_udp_side_channel_is_offered_over_quic` drives
an IronRDP client that asks for UDP by hand (our own client never asks over a supplied stream),
offered it over TCP and not inside QUIC; seen to fail before QUIC connections were marked.

### Task 5: The client chooses QUIC and falls back to TCP

**Crates:** `rmstsc-session` (new `quic/mod.rs`, `quic/choose.rs`, `quic/verify.rs`;
`ironrdp_engine.rs`, `target.rs` or where `Target` lives, `pinning.rs`); `rmstsc`
(`args.rs`, metrics); `rmstsc-gui` (`main.rs`, `session.rs`).

- [x] `Target.own_transport: Option<QuicOffer { port }>`; flags `--own-transport`,
  `--no-own-transport`, `--quic-port`.
- [x] The choice of recommendation 10, as the stream connector of the fork change: the QUIC
  handshake alone, the wait, then "none". No TCP connection of ours. Pure rule
  `wait_for(server_answered_before, sticky)` with unit tests.
- [x] The certificate verifier: the rule of `pinning.rs` for QUIC's handshake; a rejection
  becomes `CertificateRejected` with the same details as today.
- [x] The sticky fallback: per server, cleared by a route change (`NetworkChanges`) or after
  5 minutes.
- [x] A QUIC handshake that gets no answer never reaches the supervisor as a failed attempt;
  only the RDP connection's outcome does, classified as today. A rejected certificate is the
  exception: it ends the attempt as a certificate failure, as on TCP.

**Failing tests first:**

- `with_quic_answering_the_session_runs_inside_it` and
  `with_udp_silent_the_session_runs_over_tcp_within_the_wait` (the chaos relay silent).
- `one_logon_per_attempt_whichever_transport_wins`: the test server counts CredSSP exchanges;
  with QUIC completing just after the wait the count is one.
- `the_choice_leaves_no_trace_on_the_server`: after a connect inside QUIC and after a fallback
  the server's throttle holds no failed logon for the address, no connection was preempted and
  the address is not in the evicted list.
- `a_rejected_certificate_over_quic_does_not_fall_back_and_is_not_sticky`: after the user's
  yes (a pin) the next attempt runs inside QUIC.
- `a_wrong_password_stops_at_once_over_quic`: `StopReason::AuthFailed`, one logon counted.
- `an_untrusted_certificate_is_reported_before_any_credential_over_quic`.
- `after_a_failed_handshake_the_next_attempts_do_not_wait`, `a_route_change_tries_quic_again`.
- `a_quic_connection_lost_in_a_session_reconnects_over_tcp_with_the_cookie`.

**Done:** automated checks pass. By hand: the headless client against plan 5's server on
`nuck10` (started by hand with the new flags on its test port) connects inside QUIC; with the
UDP port not opened in the firewall it connects over TCP after the wait; times recorded.

Done 2026-12-18 on the laptop (ARM64). `rmstsc-session`'s module `quic`: `OwnTransport` is the
stream connector IronRDP asks at every connection; per attempt it tries the handshake alone on an
endpoint that runs on the thread `rmstsc-quic`, waits as `choose::wait_for` says (400 ms, 1.5 s for
a server that answered earlier in this run of the program, none while sticky) and otherwise
declines, so IronRDP connects by TCP as before; a handshake that completes late is closed without a
stream. What the client remembers about each server (name and QUIC port) lasts for the run of the
program, a new session of the window included; an unanswered handshake keeps it on TCP until the
route changes (`NetworkChanges`, now also given to the engine with `with_network_changes`) or 5
minutes pass. A server that answers with a refusal leaves that attempt to TCP but is not sticky.
QUIC's TLS reuses IronRDP's own client configuration for RDP's TLS
(`ironrdp_tls::rustls_client_config`) with the rule of `pinning.rs` as its callback, then sets
`rmstsc/1`, no early data, no resumption, no key log. IronRDP offers no way to name a provider for
it, so the configuration is built on the process's provider and refused at construction unless its
cipher suites and key exchange groups are aws-lc-rs's; a configuration built by hand would need the
root store from `rustls-native-certs`, which this crate does not depend on. A rejection noted by
that callback ends the attempt as a TLS failure (a marker error the engine classifies), and with the
window's question as `CertificateRejected` with the same details as on TCP; it neither falls back
nor sticks. Where RDP's last messages did not arrive (at IronRDP's reconnect prompt, or a run that
ends as a lost transport), the engine reads the server's close code: logoff, refused logon,
disconnected by Windows and Windows gone are final. The client has its own copy of the table
(`OwnTransportClose`); a test in `rmstsc-server` checks that both agree, until `rmstsc-wire`.
`break_connection` closes the QUIC connection. Flags `--own-transport`, `--no-own-transport`,
`--quic-port` in the CLI and the window (off by default); the CLI's metrics gain `transports`, one
entry per connection. Tests: 11 end to end in `rmstsc-server/tests/e2e_own_transport.rs` and 2 in
`rmstsc-session/tests/own_transport.rs` (a stand-in QUIC server that relays to the RDP test server
and closes with a given code), both added to `just e2e`; 13 unit tests; 2 flag tests and a metrics
test. Every behaviour test end to end was seen to fail with the connector or the close-code lookup
switched off, and the pure rule against a stub. Deviations: "the address is not in the evicted list"
is checked with the server's counters (no failed, delayed, dropped or refused logon, no connection
ended while the session lives), since the server counts no evictions; the lost-connection tests
break the connection with the display reset, whose cookie resume is the supervisor's uncounted path.
In `one_logon_per_attempt_whichever_transport_wins` an assertion this work had added itself (the
server counts the late handshake) was dropped: the client closes that handshake at once and the
server may not count it; no existing test changed. Found while running them: a cookie resume while
the server still holds the session it replaces is taken by the server as a new logon (IronRDP renews
its cookie on a preemption), over TCP as well; so the test of a QUIC connection lost in a session
lets the server see the end before UDP is blocked, as the idle time would on both sides. A display
reset the supervisor is not listening for is not remembered, so the tests ask again until it is
heard. Still to do by hand: against plan 5's server on `nuck10` started with `--own-transport` on
its test port, the headless client connects inside QUIC; with the UDP port not opened in the
firewall it connects over TCP after the wait; the times of both. Linux and Windows x64 in CI.

### Task 6: Pause and resume

**Crates:** `rmstsc-session` (`quic/pause.rs`, `engine.rs`, `supervisor.rs`, `network.rs`,
`tests/supervisor.rs`); `rmstsc-resilience` (only if a pure rule moves there); `rmstsc-server`
(`quic/mod.rs`, `liveness.rs`, `hooks.rs`, `gfx.rs`, `sessions/handoff.rs`, `screen.rs`); `rmstsc-gui` (`ui.rs`,
`app.rs`, `status.rs`); `rmstsc` (metrics `pauses_ms`).

- [x] Client: paused after 3 s without a packet (read from the connection's receive counters
  twice a second), resumed at the next packet. `EngineEvent::Paused` and `Resumed`,
  `SessionEvent` the same. Input typed while paused is dropped, as while reconnecting, and
  held keys are released on resume.
- [x] On a route change while connected or paused: a new socket, `Endpoint::rebind`.
- [x] The dead-server probe of recommendation 8, in the QUIC module, paced by
  `rmstsc-resilience`'s backoff, never with a credential; its connection is the one handed to
  IronRDP's next request for a stream.
- [x] `--silence-timeout` is not applied on a QUIC connection.
- [x] After the idle time the connection ends as `TransportLost`; nothing else in the
  supervisor changes.
- [x] Server: stalled after 3 s without a packet from the client. Encoding stops, every held
  key and button is released, the 15 s limit on unacknowledged frames (`gfx.rs`) is not applied
  on a QUIC connection; a key frame when packets return; the session and its agents are kept.
  A path from a new address is checked against the address policy. At the idle time
  the connection is ended; in a Windows session the park's grace is counted from the moment
  the stall began, so 75 s in all.
- [x] The window: a card for the pause, distinct from the reconnect card; the picture stays,
  dimmed.

**Failing tests first:**

- Supervisor, scripted engine, paused time: `a_pause_counts_no_attempt_and_no_outage`,
  `a_pause_that_ends_resumes_without_a_prompt`,
  `a_pause_that_outlasts_the_limit_becomes_a_lost_transport_and_reconnects_as_before`.
- End to end through the chaos relay: `silence_for_ten_seconds_pauses_and_resumes_one_connect`
  (the server's logon count stays one), `a_changed_address_keeps_the_session`
  (`change_address()`), `a_rebind_after_a_route_change_keeps_the_session`,
  `a_server_restarted_during_a_pause_is_found_by_the_probe_and_reconnected`,
  `a_wrong_password_is_never_sent_by_a_pause_or_a_probe` (the server counts logons).
- `a_key_held_when_the_link_goes_is_released_on_the_server_within_four_seconds`,
  `a_still_screen_stalls_and_resumes_like_a_moving_one`,
  `a_client_returning_from_a_refused_address_is_ended`,
  `the_silence_timeout_does_not_end_a_paused_session`.
- Server: `a_stalled_client_is_kept_for_the_limit_and_gets_a_key_frame_on_return`,
  `the_grace_period_is_counted_from_the_stall`.

**Done:** automated checks pass. By hand on the laptop against `nuck10` (headless client,
`metrics.json`): the firewall cut of 26 s, Wi-Fi off for 30 s, Wi-Fi to cable; each against
the targets table.

Done 2026-12-18 on the laptop (ARM64). Client: `quic/pause.rs` holds the times (`PauseTiming`: read
twice a second, paused after 3 s, a probe's handshake 3 s, its confirmation 2 s, probes paced by the
backoff rule from 0.5 s to 5 s, a new socket every second while paused); the silence rule itself is
`rmstsc_resilience::Silence`, shared with the server. Each QUIC connection the client uses is watched
on the QUIC thread: paused and resumed by its count of received datagrams, a new socket
(`Endpoint::rebind`) after a route change, and while paused the probes. A probe that completes while
the paused connection stays silent 2 s more closes the paused one; IronRDP then reconnects as after
any lost transport, and its request for a stream gets the probe's connection (if under 4 s old: the
server closes a connection without a session stream after 5 s). The engine passes the pauses on as
`EngineEvent::Paused` and `Resumed` (a resume only after a pause it passed on and no reconnect prompt
since) and applies `--silence-timeout` only outside QUIC; `IronRdpEngine::with_pause_timing` lets
tests shorten the times. The supervisor counts nothing for a pause, drops input while paused, and
sends `InputReset` before `Resumed`, so the window lets go of its keys. Server: `QuicLimits` gained
`stall` (3 s), `stall_poll` (0.5 s) and `idle` (75 s, now the endpoint's idle time). After its logon a
QUIC connection is watched on the QUIC thread: stalled after 3 s without a packet (its kill switch
says so, the capture loop encodes nothing, every key and button is let go through a hook the server
sets on `Connections`), heard again at the next packet (the capture loop restarts with the whole
picture, a key frame with H.264), and closed with `Refused` when it goes on from an address the policy
refuses. The kill switch knows a QUIC connection, and `gfx.rs` does not end one for unacknowledged
frames. The moment a stall began is noted by the connection's address and handed with its end to
`LogonHandoff::connection_ended_after_silence`; `Handoff::connection_ended_since` parks the Windows
session from that moment, so the grace ends 60 s after the stall began, which the idle time (75 s)
has passed when the connection ends. Window: `Status::Paused` with its own card ("Network lost:
waiting", how long, no "Try now"), the picture dimmed; the info panel's state says "Paused (network
lost)". CLI metrics: `pauses_ms`. `rmstsc-chaos`'s relay gained `change_address_to(address)` and
`set_follow_client_moves`, which moves its upstream socket when the client takes a new socket, as a
NAT does. Tests: 10 end to end in `rmstsc-server/tests/e2e_pause.rs` (added to `just e2e`, about 65 s;
most with the times shortened to 1 s), 4 supervisor tests, unit tests for the silence rule (3), the
probe pacing and the times (2), the limits (1), the hooks (1), the grace from the stall (1), the
window's card (1), the metrics (1), the relay (2). Found while testing: after a silence of 10 s the
server's `quinn` connection cannot answer at all, acknowledgements included, until its next loss
probe, whose interval doubles with each one sent (15 s and more): its congestion window is full of
the silence's unacknowledged packets and `quinn` sends no acknowledgement alone while stream data
waits. A new path counts bytes in flight afresh, so the paused client takes a new socket every second
(not in the plan; a route change alone would not do). Deviations: the end-to-end tests are in a file
of their own rather than in `e2e_own_transport.rs`; a still screen's whole picture shows only as an
H.264 key frame (IronRDP's bitmap encoder sends only changed tiles), so the still-screen test checks
the key frame where the client decodes H.264 (Windows) and otherwise only the stall and its end;
the stalled-client test runs on bitmaps and counts the capture's batches (new `screen_batches`),
since with H.264 the client's full acknowledgement window stops encoding during a silence anyway;
`network.rs` needed no change. No test covers the 75 s idle end end to end with the plan's times (the
supervisor test and one with the server's idle time at 6 s do), nor a real Windows session's grace
end to end. Still to do by hand on the laptop against `nuck10` (headless client, `metrics.json`):
the firewall cut of 26 s, Wi-Fi off for 30 s, Wi-Fi to a cable; each against the targets table.
Linux and Windows x64 in CI.

Corrected 2026-12-19, a race between a pause's new socket and a probe: a server completes a handshake
only from the address it began at, so a socket changed under way left the client with a connection it
took for complete and the server did not know. The reconnect ran into it, paused again and lost about
4 s (about one run in eight of the restarted-server test; no second logon). Now a probe's connection
is used only once the server confirmed the handshake (`quinn` 0.11 has no event for it: its count of
received HANDSHAKE_DONE frames is read, for at most 1 s or four round trips); an unconfirmed one is
closed and probing goes on. The endpoint keeps its socket for the first 0.5 s of a probe (or three
round trips) and from its completion to its confirmation, the rebind after a route change included;
otherwise new sockets come as before. Tests, seen to fail first:
`a_probes_connection_the_server_never_confirmed_is_not_used` and
`new_sockets_while_paused_do_not_break_a_probes_handshake`.

### Task 7: The connection's figures in the info panel and the metrics

**Crates:** `rmstsc-session` (`quic/stats.rs`, `link.rs`); `rmstsc-gui` (`media_rows.rs`,
`app.rs`); `rmstsc` (metrics); `rmstsc-server` (`stats.rs`).

- [x] Transport row: `QUIC`, `QUIC (paused 12 s)`, `TCP (QUIC not answered)`, and today's
  texts on TCP. Round trip (smoothed and lowest), receiving and sending, packets lost, the
  path's packet size. Pauses counted beside reconnects.
- [x] Metrics: `transport`, `round_trip_ms_min`, `round_trip_ms_last`, `bytes_in`, `bytes_out`,
  `lost_packets`, `pauses_ms`.

**Failing tests first:** the row texts as pure functions (`media_rows`), one end-to-end test
that the metrics name the transport and count a pause.

**Done:** automated checks pass; `--log-info-panel` against `nuck10` recorded.

Done 2026-12-18 on the laptop (ARM64), except the recording against `nuck10`. `quic/stats.rs`
holds `QuicStats`, one reading of the current QUIC connection from quinn's statistics (smoothed and
lowest round trip, UDP bytes in and out, packets lost and sent, the path's packet size, and the
connection's id, since the counters start at zero with every connection); quinn keeps the lowest
round trip itself. `OwnTransportState::stats` gives it while the session runs inside QUIC. The
window's info panel, with the own transport on: Transport reads `QUIC`, `QUIC (paused 12 s)`, or
on TCP today's text with "QUIC not answered" added (`TCP (QUIC not answered)`, `TCP + UDP (QUIC
not answered)`); inside QUIC the rows "Round trip, QUIC" (smoothed, lowest beside it), Receiving
and Sending (the QUIC connection's bytes), "Packets lost" (of those sent) and "Path packet size"
take the place of TCP's round trip; the round-trip graph gets a QUIC line, the tiles say QUIC; and
"Pauses" stands beside Reconnects (count and the last one's length). Without the own transport
nothing changes. The headless client's metrics: `transport` (the latest connection's, `tcp`
without the own transport), `lost_packets` (summed over QUIC connections), and the round trip
and bytes from the QUIC connection inside QUIC; the sampling and the transport per connection
moved into `Metrics::sample` and `Metrics::observe`, which `main.rs` and the test call. Tests:
3 row tests in `media_rows`, pause counting in `stats.rs`, `QuicStats` from quinn's figures, 2
metrics tests in `cli.rs`, all seen failing first; a history test for QUIC readings and the
end-to-end test in `e2e_pause` (the metrics, fed from a real paused and resumed session, name
`quic`, count one pause of at least the 2 s silence, no reconnect, the QUIC connection's bytes
and round trip), written after their code and not seen failing. `rmstsc-server` takes `rmstsc`
as a dev-dependency for that test. The server's `stats.rs` needed nothing. Not covered by a test:
the panel's layout of the new rows (`app.rs`, `ui.rs`). Still to do: `--log-info-panel` against
`nuck10` over the own transport.

## Stage 2: input and picture beside RDP

### Task 8: The messages, and input on its own stream

**Crates:** `rmstsc-wire` (new: `lib.rs`, `hello.rs`, `input.rs`, `frame.rs`, `feedback.rs`);
`rmstsc-session` (`quic/media.rs`, `ironrdp_engine.rs`); `rmstsc-server` (`quic/media.rs`,
`input.rs` or where RDP input is handled).

- [x] `rmstsc-wire`: all four message kinds with encode, decode and limits (the frame and
  feedback kinds are used from task 9).
- [x] Hello each way after the logon; the fallback to RDP for everything when it is missing.
- [x] Input on its stream at the highest priority; the switch rule (only with nothing held).

**Failing tests first:**

- `rmstsc-wire`: round trips for every message; `an_oversized_or_truncated_message_is_refused`;
  `an_unknown_feature_bit_is_ignored`; `a_higher_version_falls_back_to_the_lower`.
- `keys_and_mouse_reach_the_input_sink_in_order_over_the_input_stream`.
- `a_key_press_is_not_delayed_by_a_paste`: the chaos relay limited to 5 Mbit/s with 10 ms
  delay each way and a queue of 50 ms, a 20 MB clipboard transfer running; a key event
  reaches the server's sink within 100 ms. The same test with input on RDP is kept as a recorded comparison, not a limit.
- `a_client_without_the_feature_sends_input_by_rdp`, `no_input_is_sent_twice_at_the_switch`.
- `input_is_never_logged` (the log of a test session is searched for a typed marker).

**Done:** automated checks pass on Windows and Linux.

Done 2026-12-18 on the laptop (ARM64). New crate `rmstsc-wire` (std and `bytes`, no I/O): the
stream kinds (a unidirectional stream's first byte), `Hello` (version, features, codecs, behind a
length so a later version's fields are skipped; unknown bits dropped; `agree` takes the lower
version and what both offer), `InputMessage` (encoded fast-path events with a length, at most
1 KiB; its `Debug` shows only the size), `FrameHeader` (number, epoch, codec, flags, capture time,
surface, up to 256 regions, the access unit's length up to 32 MiB) and `Feedback` (a frame's
report, "key frame needed"). Decoding works on a growing buffer; a size over its limit is refused
as soon as it is known, a stream that ends inside a message is truncated. The order of the hellos:
the server sends its hello when the logon is accepted and raises the client's limit to 4
unidirectional streams; the client answers with its own on a stream of its own, so it never
opens a stream before its logon (which still closes the connection). A side without the other's
hello within 5 s (the client counts from its `Connected`) uses RDP for everything; on the server
this is logged and counted, and it matters for the picture from task 9, since the server reads
input on whichever path the client sends it. With both offering own input the client opens the
input stream at priority 100 (hellos 50, the session stream 0). The client routes its input in a
task on the caller's runtime (`quic/media.rs`, `route_input`), not in the engine's loop on
IronRDP's thread: with the routing there a key waited up to 46 ms for that thread while it
prepared a 20 MB paste, and the first measurement was 327 ms. `InputSwitch` moves input from RDP
to the stream at the first batch sent while nothing is held (keys, Unicode keys, buttons), keeps
it there for that connection, and starts over at every logon. The server decodes the events with
`ironrdp-pdu` and gives them to the same input handler RDP's input reaches (now shared behind a
lock, `input::SharedInputHandler`), only while that connection carries the session. A malformed
or oversized message, a second hello or input stream, an input stream the hellos did not agree
on, a frame or feedback stream from the client, or a bidirectional stream after the logon closes
the connection with the new close code 20 (`BrokenProtocol`, in both tables). The chaos relay
already limited rate with a queue; nothing was added to it. Tests: `rmstsc-wire` 16 (13 seen
failing first with the decoders disabled; the stream-kind, `Debug` and "only what both offer"
tests passed from the start); 6 in the new `e2e_wire_input.rs`, all seen failing first against
stubs; 3 unit tests of the switch and the encoding in `rmstsc-session` and 1 of event decoding in
`rmstsc-server`, written with their code. `input_is_never_logged` captures every thread's log at
every level and searches it for three typed characters and their codes; with a log line of the
decoded events added on purpose it failed, and passes without it. A key press during a 20 MB paste
(5 Mbit/s, 10 ms each way, 50 ms queue) reached the sink in 44 to 70 ms on the stream (four runs), 33.5 to
36.5 s on RDP, after the paste had ended (the recorded comparison). Not covered by a test: the
server's 5 s without a client hello (no client of ours omits its hello), and a client hello
answered after the server's 5 s. Open: Windows x64 and Linux (CI).

### Task 9: A stream per frame

**Crates:** `rmstsc-server` (`gfx.rs`, `screen.rs`, new `carrier.rs`, `quic/media.rs`,
`refine.rs`); `rmstsc-session` (new `quic/frames.rs`, `graphics_adapter.rs`, `media.rs`,
`ironrdp_engine.rs`); `rmstsc` (a counting sink for the headless client).

- [x] Server: the carrier interface; `EgfxCarrier` is today's code moved, `StreamCarrier` the
  new one. Frame numbers, the epoch count, capture time. A key frame at the start of every
  epoch and whenever the client asks.
- [x] Client: the reader, ordering, the epoch rule, the decoder from the engine's factory, the
  shared sink, feedback per frame. A decode error asks for a key frame and shows nothing until
  it arrives.
- [x] The sharp pass counts an area sharp only when its sharp frame is acknowledged as shown.
- [x] Frame timings (`SharedMedia`) and the codec row work as on RDP.
- [x] Offered only with GPU composition or the headless sink; otherwise H.264 stays in RDP's
  channel.

**Failing tests first:**

- `the_pattern_reaches_the_sink_through_frame_streams` (OpenH264 and, where present, the GPU
  encoder): the dumped picture equals the one through RDP's channel in the still parts.
- `no_picture_data_travels_in_rdps_graphics_channel_on_the_own_carrier` (byte counts).
- `frames_are_shown_in_order_when_streams_finish_out_of_order` (the reader fed by hand).
- `a_frame_of_an_older_epoch_is_dropped_and_one_of_a_newer_waits_for_the_reset` (a resolution
  change in the end-to-end test: `ModeScreen`).
- `a_decode_error_asks_for_a_key_frame_and_nothing_wrong_is_shown`.
- `set_up_commands_and_a_frame_never_interleave_in_the_sink`: a recording sink sees every
  `start_frame` followed by its own `end_frame` with a reset arriving in between.
- `an_area_is_sharp_only_after_its_sharp_frame_is_acknowledged`: with the feedback withheld
  the server sends the sharp frame again after the next change; with it, once.
- `ten_blinks_are_ten_small_frames` (plan 5's test, on the new carrier: no key frames).
- `a_client_without_composition_keeps_h264_in_rdp`.

**Done:** automated checks pass. By hand: the window against plan 5's server on `nuck10`,
scrolling console text and a full screen of moving text: 60 frames per second in each second,
the picture checked by eye, the info panel's rows.

Done 2026-12-18 on the laptop (ARM64), apart from the hand check on `nuck10`, which is open. The
server's capture thread hands each frame to a carrier (`carrier.rs`): `EgfxCarrier` is the code
that sent frames in RDP's graphics channel, moved unchanged; `StreamCarrier` writes each frame on
a unidirectional stream of its own at the session stream's priority (kind byte, `FrameHeader`,
access unit) from the QUIC thread. The client has room while fewer than 4 frames await its
report. Numbers count from 1 per connection and the epoch is the number of surfaces the
connection's graphics channel made (each comes after a reset); both live in the connection's
`FrameLink`, so a mode change's new capture thread goes on counting. A key frame starts every
epoch (as before) and follows every request on the feedback stream. Surfaces, resets and
mapping stay in RDP's channel. Frames move to streams once both hellos offer own frames and
every frame sent in RDP's channel is acknowledged, starting with a key frame; in the tests the
hellos always came before the client's graphics pipeline, so no frame ever went in RDP's
channel except in the test that delays the client's hello. The server offers own frames always;
the client offers them only with a graphics sink, H.264 and a decoder (the window has a sink only
with GPU composition; the headless client now has a counting sink, `rmstsc::sink`, with the own
transport only). On the client, the QUIC thread reads each frame stream whole and hands it to a
thread per connection ("rmstsc-frames"), where `quic::frames::Reader` orders by number, keeps the
epoch rule (older: dropped and reported dropped; newer: held until RDP's channel made the
surface), decodes with a decoder from the engine's factory (the timed one, so `SharedMedia`'s
decode times include these frames) and draws through the connection's `SinkAdapter`, so the frame
record, the codec row and `FrameReady` are as on RDP. That adapter is shared
(`graphics_adapter::SharedAdapter`): IronRDP's handler (`RdpSide`) forwards every call to it and
marks RDP's own frame from start to end; the reader draws a whole frame under the lock and waits
while RDP's channel is inside a frame (at most 1 s). A decode error asks for a key frame once,
resets the decoder and shows nothing until a key frame. Every frame is reported (arrival time,
decode time, shown or dropped). The sharp pass on streams (`refine::Policy`): an area sent sharp
is awaited until its frame is reported shown; reported dropped, it is due at once; still awaited
1 s after its frame, it is due again with the next frame sent. RDP's channel keeps counting it
sharp at once. A client frame stream, a second feedback stream or one the hellos did not agree on
closes the connection with code 20. Counters: `h264_rdp_frames`/`_bytes`,
`h264_stream_frames`/`_bytes`, `stream_frames_shown`/`_dropped`, `stream_key_frames_asked`,
`quic_feedback_streams`. Tests: the reader's 4 (in order, without the sink, epochs, decode error)
and the shared adapter's interleaving test, all seen failing against stubs; the policy's 2
(acknowledged sharp pass, dropped sharp frame), seen failing against stubs; the headless
counting sink, seen failing (missing); the stream carrier's unit test, written with its code.
New `e2e_frames.rs`, 6 tests: the pattern through frame streams equals the one through RDP's
channel in the still parts (OpenH264: identical; the GPU encoder: mean difference 0.004, largest
8 of 255), no picture data in RDP's channel on the own carrier, ten blinks are ten small frames
on streams (675 bytes, no key frame), a client without composition keeps H.264 in RDP, a
resolution change (two of them) draws only onto the surface of the current epoch, and frames
move from RDP's channel to streams when the client's hello comes 1.5 s late. Four of them were
seen failing (no frame on a stream) against a server that did not offer own frames; the one
without composition passes either way, and the late-hello test was written after the code. Not
covered by a test: the frame timings and codec row in the info panel (they go through the same
adapter code as RDP's frames), a reset frame stream (task 10), and a GPU picture from the
decoder on a frame stream. Open: Windows x64 and Linux (CI), the hand check on `nuck10`.

### Task 10: After a stall, one fresh frame

**Crates:** `rmstsc-server` (`carrier.rs`, `screen.rs`, `quic/media.rs`); `rmstsc-session`
(`quic/frames.rs`).

- [x] The carrier's own account of frames and bytes the client has not acknowledged, and
  `ready()`: those bytes under three quarters of the congestion window and fewer than 4 frames
  awaiting the client (recommendation 7, first use).
- [x] Stale: when the oldest unfinished frame is older than the larger of 250 ms and four
  round trips, the server stops encoding; when the connection moves again it resets the
  unfinished frame streams and sends a key frame flagged "restart" of the screen as it is. The
  client drops what it holds from before the restart and starts its decoder over.
- [x] Nothing is captured while not ready, so Windows keeps adding up the changed areas, as
  today.

**Failing tests first:**

- `while_the_link_is_silent_nothing_is_encoded` (encoder call count through the chaos relay).
- `after_silence_one_restart_frame_arrives_and_it_shows_the_current_screen`: the pattern moved
  during 3 s of silence; the first frame shown afterwards is the pattern's current state, and
  no frame from before is shown after it.
- `a_reset_frame_stream_is_not_decoded`.
- `a_slow_link_gets_fewer_frames_not_older_ones`: at 1 Mbit/s the age of each shown frame
  (shown time minus capture time) stays under 250 ms plus the round trip.

**Done:** automated checks pass on Windows and Linux.

Done 2026-12-18 on the laptop (ARM64); Windows x64 and Linux are CI's. The stream carrier keeps
each frame it has not had reported with its bytes and when it was handed over, and takes a frame
only while fewer than 4 await and their bytes are under three quarters of the connection's
congestion window (no bytes awaited is always room). The QUIC side reads the window, the
smoothed round trip and the time of the client's last packet (quinn's receive counters) every
10 ms for it. Stale is read as "the link stopped moving": the oldest awaited frame is older than
the larger of 250 ms and four round trips **and** nothing came from the client for as long. Read
literally (the frame's age alone), a key frame that takes longer than 250 ms on a slow link would
be given up and sent again without end; a slow link that still moves gets fewer frames through
the window rule instead. When stale, the carrier gives the awaited frames up (the QUIC side
resets every frame stream still in flight with code 1; a stream is kept until quinn reports the
client received it whole) and takes nothing until a packet comes from the client after that; the
capture thread then sends the whole picture as a key frame, which the carrier flags "restart".
The connection's stall rule (task 6) is folded in on frame streams: a stall gives the frames up
the same way, and its end no longer asks for a whole frame there (the carrier's restart is that
frame), so one key frame follows; in RDP's graphics channel the stall rule is as before. The
client's reader, on a restart frame, drops what it holds from before (reported dropped), moves its
next number to it, ignores frames from before that come later and starts its decoder over; a
reset stream never reaches it (as before). Counters: `stream_stale`, `stream_frames_reset`,
`h264_restart_frames`. `FrameFlags::RESTART` was already in `rmstsc-wire` with its round trip.
Tests: the carrier's 3 (window share, stale and restart, a stall gives up at once), seen failing
against stubs; the reader's `a_reset_frame_stream_is_not_decoded`, seen failing (the restart frame
waited for the frames given up). In `e2e_frames.rs`, with a new test screen that writes its
picture's number in blocks along the bottom (so the sink tells each shown frame's age), through
the UDP relay: `after_silence_one_restart_frame_arrives_and_it_shows_the_current_screen` was seen
failing against the code before this task (the first frame shown after 3 s of silence had been
captured 3.05 s before the link came back); `while_the_link_is_silent_nothing_is_encoded` passed
before as well (4 frames in the first 400 ms of silence, then none: the window of 4 already
stopped it); `a_slow_link_gets_fewer_frames_not_older_ones` (1 Mbit/s with a queue of 200 ms,
20 ms round trip, a 96 x 72 area of new noise in every picture, about 7 KB a frame) passed before
as well (largest age 246 ms; now 211 to 242 ms in five runs, about 14 frames a second instead of
30). With larger frames neither holds the limit: 10 KB frames, largest 289 to 369 ms (before
510 ms), 24 KB frames 708 ms (before 1065 ms); making frames smaller on a slow link is task 11's.
On this laptop's debug build a frame is about 85 ms old when shown even on an unlimited link,
most of it on the test's CPU path; that is part of every figure above. Not covered by a test: a
frame stream reset after its last byte was sent but before the client acknowledged it.

### Task 11: The encoder follows the connection

**Crate:** `rmstsc-server` (`rate.rs`, `gfx.rs`, `carrier.rs`, `quic/media.rs`, `probe.rs`).

- [x] The carrier reports per frame: whether a capture was refused for lack of window in the
  last second, the bytes the client acknowledged in that second, its unacknowledged bytes, the
  round trip, loss since the last frame.
- [x] `rate.rs` follows recommendation 7: the delivered bytes are its bandwidth figure only
  while the window held the sender back; without that for 2 s the offset steps down. The
  connection's round trip replaces the RDP probe on this transport.
- [x] A restart frame is sent at motion quality with the offset at zero.
- [x] The server's statistics log the rate, the offset and the frames skipped, once a second
  at debug level.

**Failing tests first:**

- Unit tests of `rate.rs` with a scripted carrier: `a_window_that_holds_back_raises_the_offset`,
  `two_seconds_without_holding_back_lower_it_again`, `an_idle_connection_does_not_drift`,
  `a_sender_under_the_window_is_not_capped_by_it`.
- `after_a_pause_the_quality_is_back_within_five_seconds` (the window starts at its minimum).
- Through the chaos relay with a full screen of moving pattern:
  `at_five_megabits_the_picture_stays_under_the_limit_and_current` (bytes per second within
  the limit plus a fifth after 3 s; frame age as in task 10),
  `when_the_limit_is_lifted_the_quality_returns_within_five_seconds`.

**Done:** automated checks pass. By hand on `nuck10`: a full screen of moving text with the
laptop's link limited (the chaos relay on the laptop in front of the client), figures
recorded.

Done 2026-12-18 on the laptop (ARM64), automated part; the hand check on `nuck10` is still open,
Windows x64 and Linux are CI's. The stream carrier reports before each frame (`PathReport` in
`rate.rs`): whether a capture was refused for lack of window in the last second and whether since
the last report, the bytes of frames the client reported in the last second, the bytes it has not
reported, quinn's smoothed and lowest round trip, and the packets lost since the last report (the
QUIC side reads `lost_packets` and `min_rtt` with the window every 10 ms). On frame streams
`rate.rs` looks only at that: a refusal since the last frame, with the bytes sent in the last
second over four fifths of those delivered, raises the offset as a measured burst did; the round
trip over its lowest is the queueing signal the RDP probe gave (the probes still go over the RDP
connection inside QUIC, unused there); the auto-detect, window-full and acknowledgement signals
are not looked at. Once nothing was refused for 2 s the offset steps down by 2 every 150 ms. A
restart frame goes at motion quality with the rate controller reset. In RDP's graphics channel
nothing changed. A debug line once a second gives the rate sent, the offset, the waits for the
window and the carrier's figures. Deviations, each found by measuring: "refused for lack of
window" counts only when the frames not yet reported fill the whole window (captures still stop
at three quarters): between the two the connection has room and the sender waits for the client's
reports, which come after decoding; counted at three quarters, a session after a pause sat at a
raised offset for more than 5 s with 5 KB frames, because quinn's window grows back only in
congestion avoidance and only while it is full. A refusal raises once, not on every frame of the
second after it (one refusal took the offset to 12). The sharp pass waits while the window holds
captures back: the screen is not looked at then, so it seemed still, and after a pause three
whole-screen sharp frames (216 KB each) went into the smallest window. Tests: `rate.rs` 6 new
(the plan's 4, `one_refusal_raises_the_offset_once`, `a_restart_starts_the_offset_from_zero`),
the carrier's 1, all seen failing against stubs. In `e2e_frames.rs`, with the GPU encoder
(OpenH264's quantiser does not follow the offset; the tests print SKIPPED without a GPU encoder)
and the relay at 20 ms round trip: `at_five_megabits_the_picture_stays_under_the_limit_and_current`
(a whole screen of moving grain, 13.4 Mbit/s unlimited) passed before as well (the probe's round
trip already held it); `when_the_limit_is_lifted_the_quality_returns_within_five_seconds` and
`after_a_pause_the_quality_is_back_within_five_seconds` (the pattern with 96 x 72 of noise; the
restart was a sharp frame before) were seen failing. Figures in `docs/verification.md`. The
pause test measured 1.0 to 4.9 s: close to its limit. At 5 Mbit/s the controller used about
2 Mbit/s: the round trip signal stops it well before the link is full. Not covered by a test: loss
as a signal (reported and logged, not used), OpenH264 under a limit.

Found by hand check 2026-12-19 and fixed the same day: on `nuck10` (2560 x 1600, a full screen of
changing random text) with 20 ms round trip the picture went at one frame a second, every frame
sharp and about 2.2 MB, with and without a rate limit. A sharp frame took longer than the 300 ms
in which changes count as motion; the screen was not looked at meanwhile, so the next change
looked like a single one and went sharp too. Now the time in which the client has no room for a
frame (four awaited, or the window) is left out when the quality policy judges motion and
stillness (`Policy::not_looking`, `Policy::looking` in `refine.rs`), on frame streams only. Small
changes and a single large one stay sharp, and the sharp pass comes once the screen was looked at
for 300 ms without a change. Tests: 2 new in `refine.rs` (the loop, seen failing; a guard for
small and single changes, which passed before) and
`a_screen_that_keeps_changing_goes_at_motion_quality_on_a_slow_link` in `e2e_frames.rs`, seen
failing. Left as it is: a session's first frame is still sharp, and so is the first change after
it, so on a slow link a screen that moves from the start shows two slow frames first. An area that
is still beside one that moves is sharpened later while the client often has no room.

Measured again on `nuck10` the same day: motion quality, but 56 frames in 40 s without a limit and
23 to 34 at 5 Mbit/s, and 14 frames a second in the window over Wi-Fi. Two causes, both reproduced
on the laptop and fixed. (1) The offset did not rise when a frame took over a second to get
through: a refusal counted only if the bytes sent in the last second passed four fifths of those
delivered, and nothing had been sent in that second. Now the wait itself counts
(`Network::waited`, measured by `Waits` in `rate.rs`): after a refusal by the window, a motion
frame that kept the next one waiting over 100 ms more than the lowest round trip, the client's
decoding left out, raises the offset by six steps for each halving it needs to get down to that
(a sharp frame counts as four motion frames). Going down again is as before. (2) The client's UDP
socket had Windows' default receive buffer of 64 KB: a large frame's packets arrive in bursts and
overflowed it, the server took them for lost in the network, and quinn's Cubic window fell and
grew back slowly on a link with plenty of room. The client's QUIC socket now asks for 2 MB, after
a change of route too. The relay was not at fault (it has had 4 MB buffers and dropped nothing),
and the congestion controller is unchanged. Tests: 6 new in `rate.rs` (3 seen failing; a guard
for fast links, one for the settled offset coming down, which passed before, and one for
`Waits`), `the_socket_holds_more_than_the_systems_default_buffer` in `rmstsc-session`, seen
failing, and `frames_that_take_over_a_second_go_coarser_until_they_flow` in `e2e_frames.rs`, seen
failing with the wait rule off. Note for reading the client's log: its QP 34 is the motion step's
nominal bound from the frame header; the GPU encoder's quantiser is 30 plus the offset, and only
the server's debug log has the offset. Not covered by a test: the losses by the small buffer
(only the buffer's size is checked). Open: `after_a_pause_the_quality_is_back_within_five_seconds`
misses its 5 s in some runs, before these fixes as well as after (figures in
`docs/verification.md`). Not yet measured again on `nuck10`.

### Task 12: Measured under loss; the decision on datagrams; the default

**Crates:** `rmstsc-server` (`tests/e2e_loss.rs`, new, ignored by default: it is a
measurement); `justfile` (`just loss`); `docs/verification.md`.

- [x] A measurement run through the chaos relay: round trip 5 ms and 50 ms; loss 0, 0.5, 1 and
  3 %, and bursts of 100 ms every 5 s; scrolling text and a full screen of moving pattern;
  30 s each. Recorded per run: frames per second, the 50th and 95th percentile of frame age
  and of the delay loss added, how long an older frame waited behind a newer one, key
  presses' delay, bytes sent.
- [x] The same runs over RDP in the QUIC stream (stage 1) and over TCP with RDP's UDP channel,
  for comparison.
- [x] The result against the targets table. If the 50 ms rows miss their limits, task 15 is
  proposed to the user with the numbers; if they hold, it is closed.
- [ ] If the 5 ms rows and the hand checks of tasks 6 and 9 hold, the own transport becomes
  the default (decision 5) and `--own-transport` is removed.

**Done:** the table is in `docs/verification.md`; the decision is written into this plan.

Measured 2026-12-18 on the laptop (ARM64), release build; the decisions wait for the user. New
`e2e_loss.rs`, 12 ignored series (`just loss`; `RMSTSC_LOSS_SECONDS` shortens a run): our client
with a sink that reads each picture's number, against the server through the chaos relays, 60
pictures a second at 800 x 600, scrolling console text and a whole screen of moving grain, the GPU
encoder; round trip 5 and 50 ms; no loss, 0.5, 1 and 3 % of datagrams (seeded) and 100 ms bursts
every 5 s; 30 s each after 3 s of warm-up; a key press every 200 ms. Three carriers: frame streams,
stage 1 (RDP inside the QUIC stream; the client can now leave frames out of its hello,
`IronRdpEngine::with_own_frames(false)`) and TCP with RDP's UDP side channel. The TCP proxy got a
fixed delay each way (`ChaosProxy::set_delay`, for connections accepted afterwards) and cannot
lose: for TCP the loss applies to the UDP side channel, which carries the graphics, and input on
TCP sees no loss. The shared sink and clock screen moved into `tests/common` (the clock screen got
the scrolling text and a picture interval of its own; `e2e_frames.rs` unchanged otherwise).
"Added delay" is a frame's age minus the median age of the same configuration without loss; "wait
behind" is how long a frame waited for the one before it to be shown, measured at the sink for
every carrier. Results against the targets: at 5 ms with 1 % loss, scrolling text on frame streams
shows 58.8 frames a second (target 57) and the 95th percentile of added delay is 20.7 ms, within
one frame interval plus two round trips (26.7 ms); the whole age's 95th percentile, 35.7 ms, is
over it (the test's own capture, encode and decode path alone is 16.5 ms at the 95th percentile
without loss), so the 5 ms row holds only read as added delay. At 50 ms with 1 % loss, scrolling text shows 9.0 frames a second with
180 ms added and the moving pattern 45.2 frames a second with 46.6 ms (45.4 already without loss):
**both miss the 50 ms row, so by its rule task 15 is called for.** What the numbers suggest beyond
the rule: at 50 ms a lost packet stalls the carrier's window of 4 frames awaiting the client's
report, and that window, not only retransmission, limits the frame rate; a larger window might
answer part of it without datagrams. Loss also drives the motion quantiser offset to 12 on frame
streams (cubic's window shrinks), the pattern's picture going from 24 to 28 Mbit/s to under
2 Mbit/s. Stage 1 is as good at 5 ms and collapses with loss at 50 ms (text at 1 %: 14 frames a
second, 1.4 s added); TCP with our fork's RDP UDP channel fails from 0.5 % loss on (under 6 frames
a second, sessions resumed, keys lost). Keys on the input stream: median the one-way delay plus 3
to 8 ms, 95th percentile within 17.3 ms at 5 ms and 43.2 ms at 50 ms except 62.9 ms at 3 % on the
pattern. Tests: the proxy's delay (1 seen failing against a stub, 1 guard), the hello's frame
offer (seen failing), the percentile and wait-behind helpers (seen failing against stubs). Not
measured: TCP loss, Windows' own RDP UDP, 2560 x 1600, a real link, Linux and x64. The table and
details are in `docs/verification.md`.

**Decided 2026-12-18 (the user):** task 15 is postponed, not closed: the 50 ms rows miss, but
the goal is a 3 to 5 ms round trip, where frame streams hold. If slow links matter later, the
cheaper first step is a larger window of frames awaiting the client's report, measured again
with `just loss`, before datagrams. **Still waiting:** the default. Decision 5's condition is not met: the 5 ms row holds only read as
added delay, and the hand checks of tasks 6 and 9 on `nuck10` are still open. So the own transport
stays opt-in and `--own-transport` stays; the last two boxes are open.

## Stage 3: Windows sessions and the whole

### Task 13: The service and Windows sessions over the own transport

**Crates:** `rmstsc-server` (`service.rs`, `sessions/mod.rs`, `sessions/handoff.rs`,
`service/install.rs`); the `justfile`'s package recipe only if a file is added (none is
expected).

- [x] The service's listener takes QUIC connections; media is allowed when the handoff is
  complete. Takeover, the refusal of another account, logoff and its reason, and the cookie's
  rules apply to a QUIC connection exactly as to a TCP one.
- [x] The screen agent's frames go to the stream carrier; the user agent is untouched.

**Failing tests first** (plan 6's fakes): `a_logon_over_quic_is_handed_to_windows_once`,
`media_is_allowed_only_after_the_handoff`,
`a_second_logon_of_the_same_account_over_quic_replaces_the_first`,
`a_pause_inside_the_limit_tells_windows_nothing`,
`a_pause_past_the_limit_tells_windows_the_connection_broke`,
`a_logoff_ends_the_quic_connection_with_logged_off`.

**Done:** automated checks pass. On `nuck10`, with the snapshot taken first: the package
installed with `install --firewall --trust-driver-certificate --restart-termservice`; a logon
as `test` from the window inside QUIC; the picture, 60 frames per second under motion; the
firewall cut of 26 s (no reconnect, no logon in Windows' log) and of 96 s (Windows told at
75 s, a new logon joins the same session); a second client as the same account; logoff;
uninstall, and the machine equal to the snapshot in all eleven comparisons plus the new rule
gone.

Done 2026-12-18 on the laptop (ARM64), automated part; the `nuck10` part moves to one hand-check
session with task 14. Most of it was there already: the service has taken QUIC since task 4
(`server_config` sets the own transport beside its TCP listeners with `--own-transport`, and
`install --firewall` writes the QUIC rule), and every rule of plan 6 runs in the hooks and the
handoff, which a QUIC connection goes through as a TCP one does; task 6 counted a Windows
session's grace from the stall, and the capture loop takes the carrier from the connection's kill
switch whatever the screen's source, so the screen agent's frames already went to the stream
carrier. What was missing: a session the handoff knew nothing of (`Started::Unknown`, no logon of
that address handed to Windows) still let its QUIC connection go of the limits before the logon,
so it got the hellos, the input stream and frame streams. Now the hooks let a QUIC connection go
only when `LogonHandoff::handed_over` says its address is the client's connection, whose logon was
handed to Windows or which rejoined its session (`Handoff::carries_the_client`); such a session
gets nothing beside RDP and its logon's time (90 s) closes the connection. TCP connections have no
tag this finds, so TCP is as before. Tests, in `sessions/tests.rs` with plan 6's fakes (the
service's server now optionally with QUIC on any port, `spawn_server_configured`; our client with
the own transport): `media_is_allowed_only_after_the_handoff` (the hooks with the real Windows
sessions: an unknown session, alice's handed logon, a cookie nobody checked) was seen failing
("media without a logon handed to Windows", the phase `LoggedOn`). The other five passed on the
code before and were each seen failing with the mechanism under them broken on purpose:
`a_logon_over_quic_is_handed_to_windows_once` (credentials given out without taking them),
`a_second_logon_of_the_same_account_over_quic_replaces_the_first` (another account not refused;
the live connection not reported broken first), `a_pause_inside_the_limit_tells_windows_nothing`
(a stall closing the connection), `a_pause_past_the_limit_tells_windows_the_connection_broke` (the
grace counted from the connection's end), `a_logoff_ends_the_quic_connection_with_logged_off` (a
logoff mapped to close code 0). Added, Windows only:
`the_screen_agents_frames_go_on_streams_over_quic` (the fake agent's picture as H.264 on frame
streams to a counting sink), passed before, failed with the server's frame offer switched off. The
pause tests scale the plan's times down (stall 1 s, idle 6 or 8 s, grace 4 s); the test sees the
close code of a logoff in the server's debug line, since our client reads RDP's own reason first.
Not covered by a test: the real Remote Desktop service and display driver, and the times of 75 s
and 60 s themselves. Linux and Windows x64 in CI.

### Task 14: Hand checks, documentation, merge

- [ ] By hand on the laptop against `nuck10`, both server modes: the targets table, row by
  row; clipboard text, an image and a file each way during motion; sound during a 100 MB file
  copy (gaps noted); typing during the same copy; a resize on plan 5's server; the lock
  screen in a Windows session; `--no-own-transport` on each side; UDP blocked at the firewall
  (falls back once, then stays on TCP); 30 minutes of ordinary use.
- [x] `docs/verification.md`: a section per task with what was run. `docs/reference.md`: the
  flags, the port, the firewall rule, the metrics. `CLAUDE.md`: the pin sentence, "Known
  limits", "State and next", a rule that a pause never logs on. `docs/roadmap.md`: plan 7's
  row and the direction section replaced by a pointer here. Wording shown to the user first.

Done 2026-12-19, except what the user left out or could not be done: Wi-Fi to a cable, the lock
screen, `--no-own-transport` in the window and 30 minutes of ordinary use (so the first box stays
open). Results: `docs/verification.md`, "Plan 7: the hand checks". **The default:** the own
transport stays opt-in; a full screen of new random text misses 60 frames a second (34 over Wi-Fi).

**Done:** merged into `master` by pull request after the user's review.

## Conditional

### Task 15: Datagrams with repair data (only if task 12 calls for it and the user agrees)

**Postponed 2026-12-18** (task 12's 50 ms rows miss; the user chose to postpone, see task 12).

**Crates:** `rmstsc-wire` (`fragment.rs`), `rmstsc-server` (`carrier.rs`), `rmstsc-session`
(`quic/frames.rs`); dependency `reed-solomon-simd`.

- [ ] A third carrier: a frame is cut into pieces of the path's datagram size, with
  Reed-Solomon repair pieces (at least one, a share that follows the measured loss, at most
  half); the header on every piece. The client rebuilds a frame from any sufficient set and
  reports a frame it could not rebuild; the server answers with the missing pieces if the
  frame is younger than two round trips, else with a restart frame (task 10).
- [ ] The picture's send rate is kept under the congestion window with room left for streams,
  because datagrams go out before stream data.
- [ ] Used above a round trip the measurement names; streams below it.

**Failing tests first:** piece and repair round trips with every loss pattern up to the repair
share; `a_frame_is_rebuilt_without_a_resend_inside_the_share`; `beyond_it_the_pieces_are_asked_for`;
`a_key_press_is_not_delayed_by_a_burst_of_picture`; task 12's runs again, with the limits now
binding at 50 ms.

## Open risks

- **`quinn` is 0.x** and is now a direct dependency on the path every session takes. It is
  pinned by the lock file; an upgrade is a deliberate task, as for IronRDP and wgpu.
- **The feature sets may not unify.** `reqwest` already pulls `quinn` in; if any dependency
  turns on `ring` for rustls, the ambiguous-provider panic of `CLAUDE.md` appears. Task 1 is
  the gate.
- **Migration on Windows is taken from documentation.** That a rebound socket carries on after
  Wi-Fi returns, and what Windows does with a socket whose interface vanished, is first seen
  in task 6's hand checks. If rebinding fails in practice, a pause still ends in today's
  reconnect, so nothing is lost against now.
- **Cubic on Wi-Fi.** Random loss lowers the rate although nothing is congested. Measured in
  task 12; BBR is experimental in `quinn`.
- **Two graphics paths to keep working.** RDP's channel (TCP fallback, mstsc, a client without
  GPU composition) and the stream carrier share the capture loop, the encoder and the sharp
  pass. The carrier interface is the seam; plan 5's and 6's tests guard the old path.
- **Ordering between RDP's graphics set-up and our frames** rests on the epoch count. A missed
  case shows as a frame drawn at the wrong size after a resize; task 9 tests the resize.
- **A new port open on a SYSTEM service** before any logon (recommendation 9).
- **The 75 s limit** leaves a session attached and unwatched as long as today, not longer; but
  a client that was killed now holds its session for 75 s where today a closed TCP socket is
  noticed at once. The server therefore still treats a QUIC connection the client closed as
  closed at once; only silence waits.
- **The two fork changes** must be carried across upstream upgrades until they are accepted
  there.
- **The wait before falling back** (400 ms) is a guess. Too short, and a slow first answer
  puts a session on TCP that could have had QUIC, until the next reconnect; too long, and a
  network without UDP connects visibly later, once. Measured in the hand check of the choice.
- **The window as a rate signal** is indirect (recommendation 7). If the rule oscillates on a
  real link, the answer is a controller of our own or BBR, both under "Later".
- **Bitmap updates and own frames on one surface** would not be ordered by the epoch count.
  The server sends bitmaps through RDP's graphics channel only to a client without H.264, and
  such a client gets no own frames; that this holds for every path in `screen.rs` is to be
  confirmed in the frame task, not assumed.
- **Stage 1 alone may be slower than today's UDP default** under loss, because the picture
  shares one ordered stream with everything else. That is why the own transport is opt-in
  until task 12.
- **Sound and a large file share a stream.** Unchanged from today, but no longer excused by
  TCP. Measured in task 14.

## Later

- Sound as datagrams with a codec (Opus), with the microphone when it exists.
- Clipboard files on a stream of their own.
- RDP without its inner TLS on the QUIC stream (the fork's server already has
  `TransportTls::AlreadyDone`; the client needs the counterpart and the server's key for
  CredSSP).
- Sharp coloured text first: AVC444 (two 4:2:0 H.264 streams, so any H.264 hardware does it).
- HEVC, only on the own transport: it goes through Media Foundation like our H.264, so it is a
  far smaller step than AV1. To be measured before it is planned: encode time on Quick Sync
  and on the Adreno, and the bits it saves on text. HEVC 4:4:4 is not a way to sharp text for
  us as things stand: the laptop's GPU lists only HEVC Main and Main10 for decode
  (`docs/verification.md`, inventory).
- AV1 through Direct3D 12 video encode, on a server that has the hardware.
- Long-term reference frames for a smaller restart frame, where the encoder has them.
- BBR, or a controller of our own, once measured.
- Connections through NAT (ICE, STUN, a relay); multipath (Wi-Fi and cable at once), which
  `quinn` does not have.
- Proposing the stream connector upstream.

## Decisions needed before coding starts (the user)

**Decided 2026-12-15: all nine as recommended.** The texts below are kept as they were asked.

1. **The architecture: the whole RDP session inside one QUIC connection** (recommended), with
   input and picture on their own streams, rather than a QUIC connection beside RDP over TCP.
2. **Picture on a stream per frame first, datagrams with error correction only if task 12's
   numbers at 50 ms call for it** (recommended). This departs from the roadmap's draft, which
   said datagrams. The alternative is to build task 15 unconditionally, right after task 9:
   more code and a new dependency before any measurement, in exchange for no added delay
   under random loss on slow links.
3. **How long a silent connection is kept:** 75 s (recommended: equal to today's 15 s plus
   60 s of grace, so a session is never attached and unwatched longer than now), or 120 s, at
   which the standing 75 s Wi-Fi test resumes without a reconnect.
4. **The port:** a UDP port of its own, the RDP port plus 1000 by default (recommended), or
   another rule you prefer. Sharing RDP's UDP port number would mean turning RDP's UDP side
   channel off on that server.
5. **Opt-in until measured:** `--own-transport` until task 12 passes, then the default
   (recommended), or the default from task 5 on.
6. **The new direct dependency `quinn`**, and `reed-solomon-simd` only with task 15.
7. **Two fork changes** (the supplied stream in the client, the tag of a logon in the server),
   pushed to the fork's working branch and pinned; proposing them upstream stays a separate
   yes.
8. **`nuck10`:** the standalone test server restarted with the new flags and one more firewall
   rule for its test port from task 5 on; the service's install changed in task 13.
9. **A rule for `CLAUDE.md`:** "A paused connection never logs on; the choice between QUIC and
   TCP is made before the logon, so one attempt is one logon."

## Open questions

- Should a client on battery, or on a metered network, be able to lower the keep-alive (one
  small packet a second each way while idle)?
- Is a client without GPU composition common enough for you that own frames should get a CPU
  sink in this plan, rather than staying on RDP's channel inside the stream?
- AV1: is a server with an Arc, RTX 40 or Meteor Lake GPU likely soon? It decides how early
  the second encoder back end is worth it.
