# Our IronRDP fork

IronRDP comes from `koderi-dp/Iron-rdp`, branch `rmstsc/tcp-stream-hook`, pinned by commit in
the workspace `Cargo.toml` (see `docs/IRONRDP.md` for the update procedure). The branch is upstream
`5f0c63d7db4e93ec759afaef003a968358e7eec2` plus the commits below, oldest first. Each is meant
to be small enough to propose upstream; none has been proposed yet (that needs the user's yes).

Local clone: `C:\source\projects\Iron-rdp`. List the commits with
`git log --oneline --reverse 5f0c63d7..rmstsc/tcp-stream-hook`.

## Client

| Commit | What it adds |
|---|---|
| `4ca65a40`, `a552b067` | A hook for the freshly connected TCP stream (socket options, statistics) |
| `8802edec` | The Set Error Info code kept in the disconnect reason |
| `1305c1f3` | The embedder chooses the graphics capability sets |
| `79d588b4` | The embedder supplies the graphics pipeline handler |
| `7f17f9de`, `015d3fe6` | The UDP transport set up alongside the connection |
| `a1deb0e1` | The UDP side channel's state reported to the embedder |
| `95b6a8e0` | The UDP tunnel's round trip handed to the embedder |
| `8aa1fd0b` | A session over a stream the embedder supplies (plan 7) |

## Graphics (egfx, egfx-native)

| Commit | What it adds |
|---|---|
| `e00a841d` | A debug line per graphics frame with codecs, decode and composition time |
| `2e8b9e82` | H.264 decode on the GPU through DXVA, on a D3D11 device |
| `f0d3e479` | External composition: the handler composes the surfaces |
| `aa5fc68b` | GPU-decoded pictures kept on the GPU in shared textures |
| `22bd8d7f`, `658bf387` | A Media Foundation H.264 encoder that takes Direct3D 11 textures |

## UDP transport (rdpeudp, rdpeudp-tokio)

| Commit | What it adds |
|---|---|
| `09d7cf6e`, `48e4c07f` | The connection's round trip, readable by the embedder |
| `1b66ed4d` | The transport's traffic and retransmits, readable by the embedder |

## Server

| Commit | What it adds |
|---|---|
| `c6ba4966` | The bitmap scan width in bytes, which mstsc requires |
| `a0b7fe23` | Auto-detect sent only to a client that supports it |
| `f280524b` | The bandwidth measured around a single write |
| `c3ce5810` | `ConnectionInfo::tag`: the tag of the connection that logged on (plan 7) |
| `41c10bfb` | `IncomingConnection::without_udp`: no UDP side channel offered on a connection the embedder marks (plan 7) |

## Clipboard (cliprdr, cliprdr-native)

| Commit | What it adds |
|---|---|
| `c682814d` | Clipboards created on several threads at once |
| `b75e996c`, `4af131df` | No remote or local file names in the log lines |

## Session protocol provider (`server/termsrv`, wtsprotocol)

Runs inside Windows' Remote Desktop service (plan 6); `unsafe` is allowed there under our rule.

| Commit | What it adds |
|---|---|
| `fe3fbc4a` | No panic across COM (a panic becomes `E_UNEXPECTED`) |
| `b19a48f9`, `a2f1690a` | A connection's credentials fetched once, each client waited for on its own |
| `7ac73fa8` | Credentials wiped and kept out of debug output |
| `e9140d2c` | Only a control pipe created with administrative rights is asked |
| `cc883eb3` | No user names in the debug log |
| `58d5f6ef` | A protocol version in every control-pipe message |
| `fe366f9a` | Windows' remote audio component named, so the session has a sound device |

## Display driver (idd)

| Commit | What it adds |
|---|---|
| `554819bd` | The size and field offsets of every hand-written structure asserted against the headers |
| `f6cf8b78` | No call to an IddCx function the framework does not provide |
| `f9beb2ad` | The debug log off unless asked for, and capped |
| `bed33316` | No panic unwinds out of a driver callback |
| `1849c7f6` | An ARM64 driver package |
