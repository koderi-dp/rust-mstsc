# On Windows, `bash` on PATH is often WSL's (C:\Windows\system32\bash.exe), a
# Linux shell that cannot use the Windows toolchain, so name Git Bash directly.
# Git installed elsewhere: run `just --shell <path-to-bash.exe> --shell-arg -cu <recipe>`.
[windows]
set shell := ["C:/Program Files/Git/bin/bash.exe", "-cu"]

[unix]
set shell := ["bash", "-cu"]

windows_targets := "x86_64-pc-windows-msvc aarch64-pc-windows-msvc"

# Windows: check both Windows targets, then clippy for the host.
[windows]
check:
    @command -v clang-cl >/dev/null || { echo "error: clang-cl is not on PATH. The rustls crypto provider (aws-lc-sys) needs it to build for aarch64-pc-windows-msvc. Install LLVM ('winget install LLVM.LLVM', 'scoop install llvm' or the Visual Studio 'C++ Clang Compiler for Windows' component) and put its bin directory on PATH." >&2; exit 1; }
    for t in {{windows_targets}}; do cargo check --workspace --all-targets --target $t || exit 1; done
    cargo clippy --workspace --all-targets -- -D warnings

# Linux and macOS: check and clippy for the host target.
[unix]
check:
    cargo check --workspace --all-targets
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace --exclude rmstsc-session --exclude rmstsc-server
    cargo test -p rmstsc-session --lib --test supervisor --test framebuffer
    cargo test -p rmstsc-server --lib --bins

e2e:
    cargo test -p rmstsc-session --test e2e_reconnect --test e2e_input -- --test-threads=1
    cargo test -p rmstsc-server --test e2e_server -- --test-threads=1

# Run the windowed client, for example: just gui <host> --user <name>
gui *args:
    cargo run -p rmstsc-gui -- {{args}}
