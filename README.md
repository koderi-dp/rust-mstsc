# rust-mstsc

A Remote Desktop (RDP) client written in Rust that keeps your session through network drops.
It is built on [IronRDP](https://github.com/Devolutions/IronRDP).

- Reconnects on its own after a lost link, and never retries a wrong password.
- Window with keyboard, mouse, clipboard, audio and full screen, close to `mstsc`.
- Saved passwords go only to Windows Credential Manager or the macOS keychain, and only if you ask.
- Windows x64 and ARM64 are the tested platforms. Linux builds and passes its tests; its
  clipboard, saved passwords and system keys are not done yet. On macOS (ARM64) the client has
  them; it was tried on one Mac.

## Run

```powershell
cargo run --release -p rmstsc-gui
```

This opens the connection dialog. To connect directly:

```powershell
cargo run --release -p rmstsc-gui -- <host> --user <name>
```

There is also a headless client for tests and measurements. It reads the password from the
`RMSTSC_PASSWORD` environment variable:

```powershell
cargo run --release -p rmstsc -- <host> --user <name>
```

When the server's certificate is not trusted (self-signed, for example), the window shows it and
asks; the headless client needs `--cert-sha256 <fingerprint>` and logs the fingerprint when it
rejects the certificate.

A server, `rmstsc-server`, is included (Windows only): run inside a logged-on Windows
session, it shares that desktop with our client or mstsc, as H.264 encoded on the GPU. See the
[reference](docs/reference.md#server) for what it can and cannot do.

## Build

You need Rust (the version in `rust-toolchain.toml` installs itself), LLVM's `clang-cl` on PATH,
and [`just`](https://github.com/casey/just).

```powershell
just check   # compile and lint
just test    # unit tests
just e2e     # reconnect and server tests, partly through a fault-injecting proxy
```

## Development

[Open issues](https://github.com/koderi-dp/rust-mstsc/issues) · [Milestones](https://github.com/koderi-dp/rust-mstsc/milestones) · [Development guide](docs/development.md) · [Testing](docs/testing.md) · [Benchmarks](docs/benchmarks.md)

## More

- [Reference](docs/reference.md): prerequisites in detail, all options, certificates, exit codes,
  the server.
- [Roadmap](docs/roadmap.md): what is planned and why.
- [Verification](docs/verification.md): what has been tested, on which machines.

## Licence

[MIT](LICENSE)
