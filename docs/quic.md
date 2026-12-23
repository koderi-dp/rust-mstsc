# Optional QUIC transport

[Runtime settings](reference.md#the-own-transport-plan-7) · [Verification](verification.md) · [Follow-up issues](https://github.com/koderi-dp/rust-mstsc/milestone/6)

Plan 7 carries the RDP session over QUIC when both endpoints opt in.
Standard RDP remains the default. Plan 7 measured pauses, reconnects
and frame streams. Proposed alternatives in the original design, including
repair datagrams, require separate evaluation. See the [original design and
implementation record](https://github.com/koderi-dp/rust-mstsc/pull/12).

## Design record

The original task references below correspond to the [Plan 7 record at
merge](https://github.com/koderi-dp/rust-mstsc/blob/a4d27e3d02f7325193f73b20d8e42f45a9c21304/docs/plans/07-own-transport.md).
Use the [hand checks](hand-checks.md) and verification log for current evidence.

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
  as a logoff and not retried. A session another client's logon replaced closes with a code
  of its own (7), whether or not RDP's reason went out, so the replaced client does not come
  back and take the session again. The codes are listed in `rmstsc_server::quic::CloseCode`.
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


## Operational limits

- Keep QUIC opt-in. The changing-text test at 2560 × 1600 reached about
  34 FPS over Wi-Fi against a 60 FPS target. Measure the effect of more
  frames in flight under loss before considering repair datagrams.
- The 400 ms fallback window can select TCP on a slow first response.
  After a long cut, the client can remember unavailability for five minutes.
  Verify actual interface migration separately from restoring the same link.
- A paused connection does not log on again. An explicit close releases the
  connection promptly. Silence after a killed client can keep it attached
  for 75 seconds. Account for the extra UDP listener when enabling the service.
- Preserve the standard graphics path for mstsc and fallback. Test resize
  epochs, first sharp frames on constrained links and sound during large
  file transfers. Compare measured frame age with congestion feedback.
- Recheck rustls provider selection and fork hooks when upgrading quinn.
  Use the [fork inventory](ironrdp.md) and run both transport suites.
