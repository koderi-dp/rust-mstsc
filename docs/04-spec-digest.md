# RDP Open Specifications — Implementer's Digest

Source: Microsoft Open Specifications on learn.microsoft.com, read 2026-12-09
by research agents. Figures (state diagrams, FEC equations) are images and were
not read. Section numbers refer to the named spec. Items marked *unverified*
or *inferred* need checking against the spec or a packet capture before we
code against them.

Parts: A. UDP multitransport (this file, complete). B. Graphics pipeline
(MS-RDPEGFX) and C. Core protocol and auto-reconnect (MS-RDPBCGR) are added
when their readers report.

---

# A. UDP multitransport: MS-RDPEMT, MS-RDPEUDP, MS-RDPEUDP2

## A.0 What this means for our design

1. **The specs define no fallback when UDP dies mid-session.** The UDP endpoint
   goes to Closed and "the upper layers are notified"; Soft-Sync only moves
   channels TCP → UDP, never back. In practice this means disconnect and
   reconnect. **This is the largest resilience gap in the protocol and the
   place our client and server can do better**: when both ends are ours, we
   can migrate channels back to TCP instead of dropping the session. Against a
   Microsoft peer we can only make the reconnect fast.
2. **UDP2 is reliable-only.** No FEC and no lossy mode in version 3. Lossy +
   FEC exists only in v1 (RDP-UDP-L), and may only be requested by RDP 8.0/8.1
   servers (*unverified*). So "lossy UDP + FEC" matters less for
   interoperability with current Windows than I assumed in doc 02; reliable
   UDP2 is what current Windows uses.
3. **Only dynamic virtual channels move to UDP.** The main connection, and
   DRDYNVC itself, stay on TCP. Losing TCP always ends the session.
4. **Loss detection is slow by default.** v1 declares the link dead after 65 s
   of silence; UDP2 after 16 s (Windows sends keepalives every 4 s). Our own
   endpoints should detect within a few seconds.
5. **Congestion control is left to the implementer** (v1: "some form", NewReno
   acceptable; UDP2: "delay-based rate control", no constants). Room to do
   better than the reference, for example a BBR-style controller.
6. **Enhanced RDP Security (TLS) on the main connection is mandatory** for
   Microsoft clients to bring up a UDP transport.

## A.1 MS-RDPEMT (rev 13.0) and bootstrap

**Capability advertisement (GCC blocks).**
- Client block `CS_MULTITRANSPORT` 0xC00A (BCGR 2.2.1.3.8); server block
  `SC_MULTITRANSPORT` 0x0C08 (2.2.1.4.6).
- 4-byte `flags`: `TRANSPORTTYPE_UDPFECR 0x01`, `TRANSPORTTYPE_UDPFECL 0x04`,
  `TRANSPORTTYPE_UDP_PREFERRED 0x100`, `SOFTSYNC_TCP_TO_UDP 0x200`.

**Server Initiate Multitransport Request (BCGR 2.2.15.1).**
- MCS message channel only; security header flag `SEC_TRANSPORT_REQ (0x0002)`.
- Body: `requestId` u32, `requestedProtocol` u16, `reserved` u16,
  `securityCookie` 16 random bytes.
- `requestedProtocol`: `INITITATE_REQUEST_PROTOCOL_UDPFECR = 0x01` (reliable),
  `INITITATE_REQUEST_PROTOCOL_UDPFECL = 0x02` (lossy). Spelling is the spec's.
- One PDU per transport type, at most two (3.3.5.15.1).

**Client Initiate Multitransport Response (BCGR 2.2.15.2).**
- Flag `SEC_TRANSPORT_RSP (0x0004)`; body `requestId` u32, `hrResponse` u32.
- `E_ABORT 0x80004004` = failure. `S_OK` only to a server that advertised
  `SOFTSYNC_TCP_TO_UDP`.
- With Soft-Sync on both sides the response is sent on success or failure
  (3.2.5.15.1). After a failure the client must not attempt the sideband
  channel (3.2.5.15.2).

**Security (EMT 1.3, 1.4, 5.1).** TLS over reliable RDP-UDP; DTLS (RFC 4347)
over lossy. Handshake and records travel as RDP-UDP source payloads.

**Tunnel PDUs (EMT 2.2, little-endian).**
- `RDP_TUNNEL_HEADER`: `Action` 4 bits, `Flags` 4 bits (0), `PayloadLength`
  u16 (excludes header), `HeaderLength` u8, optional `SubHeaders`.
- Actions: `CREATEREQUEST 0x0`, `CREATERESPONSE 0x1`, `DATA 0x2`. (Section
  3.1.5.4 says DATA is 0x3; treated as a spec erratum.)
- `HeaderLength` = 0x04 for create PDUs.
- Subheader: `SubHeaderLength` u8 (≥2), `SubHeaderType` u8:
  `TYPE_ID_AUTODETECT_REQUEST 0x00`, `TYPE_ID_AUTODETECT_RESPONSE 0x01`.
- Tunnel Create Request: `RequestID` u32, `Reserved` u32, `SecurityCookie`
  16 bytes, identical to the bootstrap PDU.
- Tunnel Create Response: `HrResponse` u32. Windows sends S_OK or drops.
- No data before a successful response. EMT defines no timers.

**What moves to UDP.** Selected DVC traffic only (EMT 1.3). Static channels
move only by being re-created as DVCs on a reliable tunnel (EDYC 3.1.5.4).
UDP-L must not carry fragmented DVC data.

**Soft-Sync (EDYC 2.2.5, 3.1.5.3).**
- All DVC data starts on DRDYNVC over TCP.
- Server sends `DYNVC_SOFT_SYNC_REQUEST`: `Cmd 0x08`, `Pad` u8, `Length` u32,
  `Flags` u16, `NumberOfTunnels` u16, channel lists. Flags:
  `SOFT_SYNC_TCP_FLUSHED 0x01` (must be set),
  `SOFT_SYNC_CHANNEL_LIST_PRESENT 0x02`. Each list: `TunnelType` u32,
  `NumberOfDVCs` u16, u32 channel IDs. `TUNNELTYPE_UDPFECR 0x00000001`,
  `TUNNELTYPE_UDPFECL 0x00000003`.
- Client answers `DYNVC_SOFT_SYNC_RESPONSE`: `Cmd 0x09`, `Pad`,
  `NumberOfTunnels` u32, u32 `TunnelsToSwitch`.
- No response from the client means all DVC data stays on TCP.

## A.2 MS-RDPEUDP v1 (network byte order, server UDP port 3389)

**Header.** `RDPUDP_FEC_HEADER`: `snSourceAck` u32, `uReceiveWindowSize` u16,
`uFlags` u16.

| Flag | Value |
|---|---|
| `RDPUDP_FLAG_SYN` | 0x0001 |
| `RDPUDP_FLAG_FIN` | 0x0002 (unused) |
| `RDPUDP_FLAG_ACK` | 0x0004 |
| `RDPUDP_FLAG_DATA` | 0x0008 |
| `RDPUDP_FLAG_FEC` | 0x0010 |
| `RDPUDP_FLAG_CN` | 0x0020 |
| `RDPUDP_FLAG_CWR` | 0x0040 |
| `RDPUDP_FLAG_SACK_OPTION` | 0x0080 (not used) |
| `RDPUDP_FLAG_ACK_OF_ACKS` | 0x0100 |
| `RDPUDP_FLAG_SYNLOSSY` | 0x0200 |
| `RDPUDP_FLAG_ACKDELAYED` | 0x0400 |
| `RDPUDP_FLAG_CORRELATION_ID` | 0x0800 |
| `RDPUDP_FLAG_SYNEX` | 0x1000 |

**SYN (3.1.5.1.1).** `snSourceAck = -1`. `RDPUDP_SYNDATA_PAYLOAD`:
`snInitialSequenceNumber` u32 random, `uUpStreamMtu` u16, `uDownStreamMtu` u16.
Optional correlation ID (16 bytes + 16 zero bytes; first byte not 0x00 or
0xF4, no byte 0x0D). Optional `RDPUDP_SYNDATAEX_PAYLOAD`: `uSynExFlags` u16
(`RDPUDP_VERSION_INFO_VALID 0x0001`), `uUdpVer` u16, optional `cookieHash`
32 bytes. Datagram zero-padded to the smaller MTU. `SYNLOSSY` selects lossy.

**SYN+ACK.** As SYN plus ACK; `snSourceAck` = client ISN; negotiated MTUs;
`uUdpVer` = highest common version. Final ACK may carry data.

**Versions.** `RDPUDP_PROTOCOL_VERSION_1 0x0001`, `_2 0x0002`, `_3 0x0101`.
No SYNEX on either side means version 1.

**MTU.** Range [1132, 1232]. Oversized datagrams are ignored.

**Data.** Source payload header `snCoded` u32, `snSourceStart` u32. FEC header
adds `uRange` u8, `uFecIndex` u8, `uPadding` u16.

**ACK vector.** `uAckVectorSize` u16 (max 2048), RLE elements (top 2 bits
state, low 6 bits run length), DWORD padded. RECEIVED = 0 per the example;
NOT_YET_RECEIVED = 3 is *inferred*. Ack-of-acks every 20 packets. Windows
ACKs every two source packets.

**Loss and congestion.** Lost after three later datagrams are received.
FEC packets are never retransmitted. Congestion control is unspecified beyond
CN/CWR, at most one reaction per RTT.

**FEC.** GF(2^8), reduction 0x1d; one FEC packet recovers one source packet;
coefficient = Div(1, fecIndex XOR low byte of source sequence number); block
size up to 255.

**Timers.**

| Item | Value |
|---|---|
| Retransmit timer | max(min RTO, 2×RTT); min RTO 500 ms (v1), 300 ms (v2) |
| Windows RTO backoff | doubles per retransmit, up to 120 s |
| Retransmit limit | 3 to 5, then Closed; Windows uses 5 |
| SYN / SYN+ACK | Windows: 3 retransmits, 800 ms time-out |
| Delayed ACK | 200 ms (v1); max(50 ms, RTT/2) capped at 200 ms (v2) |
| Keepalive / loss | no datagram for 65 s = Closed |

## A.3 MS-RDPEUDP2

**Negotiation.** Same v1 handshake; negotiated `uUdpVer` ≥ 0x0101 switches the
data phase to UDP2. Client SYN must carry `cookieHash` = SHA-256 of
`securityCookie`; a bad hash drops to version 2. Supported from Windows 10
1809 / Server 2019. Reliable only, MTU fixed at 1232.

**Packet (little-endian), fields in this order.** Header, ACK, OverheadSize,
DelayAckInfo, AckOfAcks, DataHeader, ACKVEC, DataBody.

- **Header (2 bytes):** 12-bit `Flags` + 4-bit `LogWindowSize` (max 15).
  Flags: `ACK 0x001`, `DATA 0x004`, `ACKVEC 0x008`, `AOA 0x010`,
  `OVERHEADSIZE 0x040`, `DELAYACKINFO 0x100`. ACK and ACKVEC are exclusive.
- **ACK:** `SeqNum` u16, `receivedTS` 24 bits (4 µs units), `sendAckTimeGap`
  u8 ms, `numDelayedAcks` 4 bits, `delayAckTimeScale` 4 bits, then
  `delayAckTimeAdditions[]` in reverse order.
- **OverheadSize:** u8.
- **DelayAckInfo:** `MaxDelayedAcks` u8 (≤15), `DelayedAckTimeoutInMs` u16.
  Defaults: 8 and RTT/2.
- **AckOfAcks:** `AckOfAcksSeqNum` u16.
- **DataHeader:** `DataSeqNum` u16.
- **ACKVEC:** `BaseSeqNum` u16, `codedAckVecSize` 7 bits, `TimeStampPresent`
  1 bit, optional `TimeStamp` 24 bits + `SendAckTimeGapInMs` u8, then coded
  vector (bit 7 = 0: 7-bit bitmap; bit 7 = 1: run with bit 6 state, 6-bit
  length).
- **DataBody:** `ChannelSeqNum` u16, then data.

**Sequence numbers.** 64-bit internally, 16 bits on the wire, recovered within
±0x8000 of a reference.

**PacketPrefixByte.** No XOR scrambling. 1 reserved bit, `Packet_Type_Index`
4 bits (0 normal, 8 dummy), `Short_Packet_Length` 3 bits. Sender pads short
packets to 7 bytes, prepends the prefix, then swaps byte 0 with byte 7. The
spec text and its examples disagree on details; **verify against a capture**.

**Retransmission.** Lost packets are resent with a new `DataSeqNum` and the
same `ChannelSeqNum`; the receiver reorders on `ChannelSeqNum`. Windows skips
channel sequence number 0. Loss thresholds and congestion constants are not
specified.

**Keepalive.** Interval ≤ 16 s; none for 16 s = Closed. Windows uses 4 s.

## A.4 Not read or not specified
- BCGR footnotes <15>, <43>; EDYC footnote <10>; all figures.
- UDP2 loss timeout and reorder threshold, v1 lossy out-of-order timer, and
  FEC ratios have no numeric values in the spec text.

---

# C. Core protocol, auto-reconnect and connection health: MS-RDPBCGR

## C.0 What this means for our design

1. **Auto-reconnect is cheap to implement and weakly specified.** The cookie
   is 28 bytes, kept in memory, and the spec gives no retry count or backoff
   ("continuously or for a predetermined number of times", 5.5). Retry policy
   is entirely ours to design.
2. **Under TLS the verifier is constant for a given cookie**, because the
   client random is taken as 32 zero bytes. The cookie is therefore a bearer
   secret: hold it in memory only, never log it, never write it to disk
   unprotected. (This revises the "persist the ARC cookie" idea in doc 01.)
3. **Always overwrite the stored cookie.** The server regenerates it whenever
   a client connects to the session and refreshes it hourly (3.3.6.2).
4. **Heartbeat gives fast drop detection**, but only if the server sends it
   and the client acts on it: `period`, `count1` (warn) and `count2`
   (reconnect) are advisory. Our client should honour them; our server should
   send them with a short period.
5. **The spec has no "do not reconnect" list.** We have to define which Set
   Error Info codes suppress auto-reconnect (proposal in C.4).
6. **`RDP_NETCHAR_SYNC` lets a reconnecting client skip connect-time
   auto-detect** by supplying the last known bandwidth and RTT. That shortens
   every reconnect.
7. **Sequence timeouts are long** (300 s client, 60 s server). Our client
   should use much shorter per-phase timeouts so a stalled connect fails fast
   and retries.

## C.1 Connection sequence (1.3.1.1)

1. **Connection Initiation.** Client: X.224 Connection Request with
   `RDP_NEG_REQ` (type 0x01, length 0x0008). Server: X.224 Connection Confirm
   with `RDP_NEG_RSP` (0x02) or `RDP_NEG_FAILURE` (0x03).
   - Protocols: `PROTOCOL_RDP 0x0`, `PROTOCOL_SSL 0x1`, `PROTOCOL_HYBRID 0x2`,
     `PROTOCOL_RDSTLS 0x4`, `PROTOCOL_HYBRID_EX 0x8`, `PROTOCOL_RDSAAD 0x10`.
   - Request flags: `RESTRICTED_ADMIN_MODE_REQUIRED 0x01`,
     `REDIRECTED_AUTHENTICATION_MODE_REQUIRED 0x02`,
     `CORRELATION_INFO_PRESENT 0x08`.
   - Response flags: `EXTENDED_CLIENT_DATA_SUPPORTED 0x01`,
     `DYNVC_GFX_PROTOCOL_SUPPORTED 0x02`,
     `RESTRICTED_ADMIN_MODE_SUPPORTED 0x08`,
     `REDIRECTED_AUTHENTICATION_MODE_SUPPORTED 0x10`.
   - Failure codes: `SSL_REQUIRED_BY_SERVER 1`, `SSL_NOT_ALLOWED_BY_SERVER 2`,
     `SSL_CERT_NOT_ON_SERVER 3`, `INCONSISTENT_FLAGS 4`,
     `HYBRID_REQUIRED_BY_SERVER 5`,
     `SSL_WITH_USER_AUTH_REQUIRED_BY_SERVER 6`,
     `ENTRA_AUTH_REQUIRED_BY_SERVER 7`.
   - TLS/CredSSP runs here, before MCS. Both sides later echo the negotiated
     protocols in Core Data as an anti-tamper check.
2. **Basic Settings Exchange.** MCS Connect Initial / Response carrying GCC
   blocks. Client: Core (0xC001), Security, Network, Cluster, Monitor, Message
   Channel, Multitransport, Monitor Extended. Server: Core (0x0C01), Security,
   Network, Message Channel, Multitransport. Client `earlyCapabilityFlags`:
   `RNS_UD_CS_SUPPORT_ERRINFO_PDU 0x0001`,
   `RNS_UD_CS_SUPPORT_NETCHAR_AUTODETECT 0x0080`,
   `RNS_UD_CS_SUPPORT_HEARTBEAT_PDU 0x0400`.
3. **Channel Connection.** Erect Domain, Attach User, Channel Joins.
4. **Security Commencement.** Standard RDP Security only; skipped under TLS.
5. **Secure Settings Exchange.** Client Info PDU (`SEC_INFO_PKT 0x0040`):
   credentials and the auto-reconnect cookie.
6. **Connect-time auto-detect** (optional), on the message channel.
7. **Licensing.** Minimal case: License Error PDU with
   `STATUS_VALID_CLIENT 0x00000007`.
8. **Multitransport bootstrap** (optional), see part A.
9. **Capabilities Exchange.** Demand Active / Confirm Active.
10. **Connection Finalization.** Client: Synchronize, Control-Cooperate,
    Control-Request, optional Persistent Key List, Font List. Server:
    Synchronize, Control-Cooperate, Granted Control, Font Map.

## C.2 Automatic reconnection (2.2.4, 5.5)

- **Server cookie `ARC_SC_PRIVATE_PACKET`:** `cbLen` u32 = 0x1C, `Version`
  u32 = 1, `LogonId` u32 (session ID), `ArcRandomBits` 16 bytes.
- **Delivery:** Save Session Info PDU (`pduType2` 38), `infoType`
  `INFOTYPE_LOGON_EXTENDED_INFO 0x3`, `FieldsPresent` with
  `LOGON_EX_AUTORECONNECTCOOKIE 0x1`.
- **Client cookie `ARC_CS_PRIVATE_PACKET`:** `cbLen` 0x1C, `Version` 1,
  `LogonId`, `SecurityVerifier` 16 bytes.
- **Verifier:** HMAC-MD5 keyed with `ArcRandomBits` over the 32-byte client
  random; under TLS the client random is 32 zero bytes.
- **Placement:** Client Info PDU extended info, `cbAutoReconnectCookie` (0 or
  0x001C) and `autoReconnectCookie`, after `performanceFlags`.
- **RDSTLS alternative:** Authentication Request with
  `RDSTLS_DATA_AUTORECONNECT_COOKIE 0x0002`.
- **Failure:** server falls back to credentials or a logon prompt and sends
  the Auto-Reconnect Status PDU (`pduType2` 50, `arcStatus` 0). The client
  should then discard the cookie.

## C.3 Connection health

- **Heartbeat PDU (2.2.16.1):** server → client, message channel,
  `SEC_HEARTBEAT 0x4000`. Four bytes: reserved, `period` (seconds), `count1`
  (missed beats before warning), `count2` (further missed beats before
  reconnect). Any received data counts as liveness.
- **Auto-detect (2.2.14):** request `SEC_AUTODETECT_REQ 0x1000`, response
  `SEC_AUTODETECT_RSP 0x2000`.
  - RTT Measure Request: 0x1001 connect-time, 0x0001 continuous. Response
    type 0x0000.
  - Bandwidth Measure Start: 0x1014 connect-time, 0x0014 continuous or
    reliable UDP, 0x0114 lossy UDP. Payload 0x0002. Stop: 0x002B, 0x0429,
    0x0629.
  - Bandwidth Results: 0x0003 connect-time, 0x000B continuous; `timeDelta`
    ms and `byteCount`; kbps = byteCount × 8 / timeDelta.
  - Network Characteristics Result: 0x0840, 0x0880, 0x08C0.
  - Network Characteristics Sync: response 0x0018 with `bandwidth` and `rtt`.
- **Server Redirection (2.2.13):** the client must drop and reconnect to the
  target with the session ID and routing token. Many `LB_*` flags; the
  relevant ones are `LB_TARGET_NET_ADDRESS 0x1`, `LB_LOAD_BALANCE_INFO 0x2`,
  `LB_TARGET_FQDN 0x100`, `LB_REDIRECTION_GUID 0x8000`,
  `LB_TARGET_CERTIFICATE 0x10000`.

## C.4 Deactivation and Set Error Info

- **Deactivate All:** client disables graphics and input; the server then
  disconnects, or sends a new Demand Active (re-running phases 9 and 10).
  Our client must handle this without tearing down the transport.
- **Set Error Info PDU (`pduType2` 47):** only sent if the client set
  `RNS_UD_CS_SUPPORT_ERRINFO_PDU`. Families:
  - Protocol-independent: `RPC_INITIATED_DISCONNECT 0x1`,
    `RPC_INITIATED_LOGOFF 0x2`, `IDLE_TIMEOUT 0x3`, `LOGON_TIMEOUT 0x4`,
    `DISCONNECTED_BY_OTHERCONNECTION 0x5`, `OUT_OF_MEMORY 0x6`,
    `SERVER_INSUFFICIENT_PRIVILEGES 0x9`,
    `SERVER_FRESH_CREDENTIALS_REQUIRED 0xA`,
    `RPC_INITIATED_DISCONNECT_BYUSER 0xB`, `LOGOFF_BY_USER 0xC`,
    `SERVER_SHUTDOWN 0x19`.
  - Licensing 0x100–0x10A. Connection Broker 0x400–0x412. RDP-specific
    0x10C9–0x1195 (for example `BAD_FRAME_ACK_DATA 0x112C`,
    `DECRYPTFAILED 0x1192`).
- **Proposed reconnect policy (ours, not from the spec):** no auto-reconnect
  after deliberate terminations (0x1–0x5, 0x9–0xC), licensing codes and most
  broker codes; capped retries after RDP-specific codes, since they indicate
  a protocol bug that will likely repeat; full auto-reconnect when the link
  drops with no error info.

## C.5 Fast-path output and surface commands

- **Header:** 1 byte (action 2 bits, reserved 4, flags 2), then a 1- or
  2-byte length. First byte 0x03 means a slow-path TPKT instead.
- **Update codes:** `ORDERS 0x0`, `BITMAP 0x1`, `PALETTE 0x2`,
  `SYNCHRONIZE 0x3`, `SURFCMDS 0x4`, `PTR_NULL 0x5`, `PTR_DEFAULT 0x6`,
  `PTR_POSITION 0x8`, `COLOR 0x9`, `CACHED 0xA`, `POINTER 0xB`,
  `LARGE_POINTER 0xC`.
- **Fragmentation:** `SINGLE 0x0`, `LAST 0x1`, `FIRST 0x2`, `NEXT 0x3`.
- **Surface commands:** `SET_SURFACE_BITS 0x0001`,
  `STREAM_SURFACE_BITS 0x0006`, `FRAME_MARKER 0x0004` (begin 0, end 1,
  `frameId` u32). Capability set 0x001C.
- **Frame Acknowledge** (from MS-RDPRFX): `pduType2` 0x38, `frameID` u32;
  0xFFFFFFFF acknowledges all in-flight frames. Capability 0x001E with
  `maxUnacknowledgedFrameCount`.

## C.6 Input

- **Slow-path** (`pduType2` 28): `SYNC 0x0000`, `SCANCODE 0x0004`,
  `UNICODE 0x0005`, `MOUSE 0x8001`, `MOUSEX 0x8002`, `MOUSEREL 0x8004`.
- **Fast-path event codes:** `SCANCODE 0x0`, `MOUSE 0x1`, `MOUSEX 0x2`,
  `SYNC 0x3`, `UNICODE 0x4`, `MOUSEREL 0x5`, `QOE_TIMESTAMP 0x6`.
- **Input capability flags:** `SCANCODES 0x0001`, `MOUSEX 0x0004`,
  `FASTPATH_INPUT 0x0008`, `UNICODE 0x0010`, `FASTPATH_INPUT2 0x0020`,
  `MOUSE_RELATIVE 0x0080`, `MOUSE_HWHEEL 0x0100`, `QOE_TIMESTAMPS 0x0200`.
- QoE timestamps let the server measure input-to-frame latency; worth
  sending from our client and using in our server.

## C.7 Not read
- Appendix A product-behaviour notes (only partly loaded; no reconnect
  attempt count found).
- 1.3.1.4 Disconnection Sequences; redirection PDU bodies; Extended Bitmap
  Data; exact bit positions in fast-path header bytes.
- CredSSP, RDSTLS and RDS-AAD handshake details (5.4.5.x).

---

# B. Graphics pipeline: MS-RDPEGFX (revision 19.0, 2026-05-11)

## B.0 What this means for our design

1. **The spec and the mstsc shaders agree exactly on colour.** The spec's
   integer inverse (403, 48, 120, 475 over 256) equals the shader constants
   1.5742, 0.1875, 0.4688, 1.8555 found in doc 03. Full-range BT.709 is
   confirmed from two independent sources.
2. **AVC444 needs one decoder instance fed both subframes in order.** The
   main and auxiliary views are consecutive frames of a single H.264 stream,
   so a decoder that reorders or drops frames breaks it. Low-latency, no
   B-frames, strict in-order output.
3. **Frame acknowledge is the only flow control**, and the spec gives no
   window size. `queueDepth` is the lever: our client should report real
   decode backlog, and our server should throttle on it. This is where
   smoothness under load is decided.
4. **H.264 profile and level are not specified** in the sections read. For
   our server, match what Windows servers emit (to be confirmed from a
   capture); for our client, accept anything the decoder can handle.
5. **ClearCodec is mandatory** for any GFX client. IronRDP has it as a
   library; the client must wire it in before advertising GFX.
6. **Caps 10.3+ allow re-advertising capabilities mid-session** to reset the
   graphics protocol. Useful for recovering from a decoder failure (for
   example falling back from hardware to software decode) without
   reconnecting.
7. **Newer Windows clients advertise unspecified versions** (0x000B0101,
   0x000B0200, 0x000B0300). Our server must tolerate unknown versions and
   confirm the highest one it knows.

## B.1 Transport

- DVC name `"Microsoft::Windows::RDS::Graphics"`, reliable channel only.
- Client sets `RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL (0x0100)` in Client Core
  Data.
- Server → client: every message wrapped in `RDP_SEGMENTED_DATA`. Client →
  server: raw PDUs, no compression.
- `RDP_SEGMENTED_DATA`: `descriptor` u8. `SINGLE 0xE0` + one
  `RDP8_BULK_ENCODED_DATA`. `MULTIPART 0xE1` + `segmentCount` u16,
  `uncompressedSize` u32, then segments `{ size u32, bulkData }`.
- `RDP8_BULK_ENCODED_DATA`: `header` u8 (low nibble
  `PACKET_COMPR_TYPE_RDP8 0x4`, `PACKET_COMPRESSED 0x20`). Uncompressed data
  still enters the history.
- ZGFX limits: 65,535 bytes per segment, history 2,500,000 bytes, minimum
  match 3. Bitstream is MSB-first; the last byte of a segment holds the
  unused-bit count. Token table in 3.1.9.1.2.4.

## B.2 Capability sets

`RDPGFX_CAPSET { version u32, capsDataLength u32, capsData }`.

| Version | Constant | Flags / notes |
|---|---|---|
| 8.0 | `0x00080004` | `THINCLIENT 0x01`, `SMALL_CACHE 0x02` |
| 8.1 | `0x00080105` | adds `AVC420_ENABLED 0x10` |
| 10.0 | `0x000A0002` | `SMALL_CACHE`, `AVC_DISABLED 0x20`; AVC444 required unless disabled |
| 10.1 | `0x000A0100` | 16 reserved bytes; implies AVC444v2 |
| 10.2 | `0x000A0200` | as 10.0 |
| 10.3 | `0x000A0301` | adds `AVC_THINCLIENT 0x40`; caps re-advertise allowed |
| 10.4 | `0x000A0400` | AVC420 may share a frame with other codecs |
| 10.5 | `0x000A0502` | scaled-output mapping required |
| 10.6 | `0x000A0600` | as 10.5 |
| 10.7 | `0x000A0701` | adds `SCALEDMAP_DISABLE 0x80` |

Cache size: 100 MB / 25,600 slots, or 16 MB / 4,096 slots with THINCLIENT,
SMALL_CACHE or 10.3.

## B.3 PDUs

`RDPGFX_HEADER { cmdId u16, flags u16, pduLength u32 }` (length includes the
8-byte header).

| cmdId | Name | cmdId | Name |
|---|---|---|---|
| 0x0001 | WIRETOSURFACE_1 | 0x000D | FRAMEACKNOWLEDGE |
| 0x0002 | WIRETOSURFACE_2 | 0x000E | RESETGRAPHICS |
| 0x0003 | DELETEENCODINGCONTEXT | 0x000F | MAPSURFACETOOUTPUT |
| 0x0004 | SOLIDFILL | 0x0010 | CACHEIMPORTOFFER |
| 0x0005 | SURFACETOSURFACE | 0x0011 | CACHEIMPORTREPLY |
| 0x0006 | SURFACETOCACHE | 0x0012 | CAPSADVERTISE |
| 0x0007 | CACHETOSURFACE | 0x0013 | CAPSCONFIRM |
| 0x0008 | EVICTCACHEENTRY | 0x0015 | MAPSURFACETOWINDOW |
| 0x0009 | CREATESURFACE | 0x0016 | QOEFRAMEACKNOWLEDGE |
| 0x000A | DELETESURFACE | 0x0017 | MAPSURFACETOSCALEDOUTPUT |
| 0x000B | STARTFRAME | 0x0018 | MAPSURFACETOSCALEDWINDOW |
| 0x000C | ENDFRAME | | |

**Flow.** Caps Advertise → Caps Confirm → Reset Graphics (`pduLength` exactly
340; width/height ≤ 32766; ≤ 16 monitors) → Create Surface (`surfaceId` u16,
`width` u16, `height` u16, `pixelFormat` u8: `XRGB_8888 0x20`,
`ARGB_8888 0x21`) → Map Surface To Output → per frame: Start Frame
(`timestamp` u32, `frameId` u32), blits, End Frame → client sends Frame
Acknowledge.

**Frame Acknowledge** `{ queueDepth u32, frameId u32, totalFramesDecoded u32 }`.
- `queueDepth` 0: no information.
- 1 to 0xFFFFFFFE: bytes buffered and unprocessed at the client; the server
  should throttle on it.
- `SUSPEND_FRAME_ACKNOWLEDGEMENT 0xFFFFFFFF`: client stops acking; server
  must not wait for acks.

**QoE Frame Acknowledge** `{ frameId, timestamp ms, timeDiffSE u16,
timeDiffEDR u16 }`: optional, caps 10.0 and later (not 10.1).

Error handling: `pduLength` mismatch should drop the connection; unknown
`cmdId` should be ignored.

## B.4 Codec IDs

`UNCOMPRESSED 0x0000`, `CAVIDEO 0x0003` (RemoteFX), `CLEARCODEC 0x0008`,
`CAPROGRESSIVE 0x0009` (Wire-To-Surface-2 only), `PLANAR 0x000A`,
`AVC420 0x000B`, `ALPHA 0x000C`, `AVC444 0x000E`, `AVC444V2 0x000F`.
A Progressive V2 id is not in the spec.

## B.5 AVC420

- `RFX_AVC420_BITMAP_STREAM` = metablock + H.264 bitstream.
- Metablock: `numRegionRects` u32, `regionRects` RECT16 × n,
  `quantQualityVals` × n (2 bytes each: `qp` 6 bits, reserved 1, progressive
  1; then `qualityVal` 0..100). Bit packing is *inferred*; verify on a
  capture. The QP values are what mstsc's deblock shader consumes (doc 03).
- Bitstream: one frame, Annex B byte-stream, YUV 4:2:0, dimensions aligned
  to 16 and cropped by `regionRects`.
- Colour, full-range BT.709, integer form:
  - `Y=(54R+183G+18B)>>8`, `U=((-29R-99G+128B)>>8)+128`,
    `V=((128R-116G-12B)>>8)+128`
  - `R=(256Y+403(V-128))>>8`, `G=(256Y-48(U-128)-120(V-128))>>8`,
    `B=(256Y+475(U-128))>>8`

## B.6 AVC444 and AVC444v2

- Layout: `avc420EncodedBitstreamInfo` u32 = `cbAvc420EncodedBitstream1`
  (30 bits) + `LC` (2 bits), then stream 1 and optional stream 2, each a
  full AVC420 stream.
- `LC`: 0 = luma frame in stream 1 and chroma frame in stream 2; 1 = luma
  only; 2 = chroma only (combine with the last luma); 3 = invalid.
- Both subframes go through the same single encoder and decoder.
- **Main view (both versions):** Y = Y444; U and V = 2×2 averaged chroma.
- **v1 auxiliary view (per 16×16 macroblock):** luma plane carries U odd
  rows and V odd rows in alternating 8-line bands; chroma planes carry
  `U444(2x+1,2y)` and `V444(2x+1,2y)`.
- **v2 auxiliary view (whole frame):** luma plane left half =
  `U444(2x+1,y)`, right half = `V444(2x+1,y)`; chroma U plane left quarter =
  `U444(4x,2y+1)`, right = `V444(4x,2y+1)`; chroma V plane left =
  `U444(4x+2,2y+1)`, right = `V444(4x+2,2y+1)`.
- **Reverse filter:** `U444(2x,2y) = 4·Ũ − U(2x+1,2y) − U(2x,2y+1) −
  U(2x+1,2y+1)`, same for V. Optionally keep the result only if it differs
  from the filtered value by more than 30.
- This matches mstsc shaders 09 and 10 (half-width and quarter-width
  offsets, factor 4, threshold 30/255), which are therefore the **v2**
  merge.

## B.7 Not read
- ClearCodec, Progressive and Alpha codec details.
- Several small structure pages (Delete Surface, Evict Cache Entry, End
  Frame, Delete Encoding Context, scaled-window mapping).
- Examples in section 4.2.
