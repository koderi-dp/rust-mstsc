set shell := ["bash", "-cu"]

targets := "x86_64-pc-windows-msvc aarch64-pc-windows-msvc"

check:
    @command -v clang-cl >/dev/null || { echo "error: clang-cl is not on PATH. The rustls crypto provider (aws-lc-sys) needs it to build for aarch64-pc-windows-msvc. Install LLVM ('scoop install llvm' or the Visual Studio 'C++ Clang Compiler for Windows' component) and put its bin directory on PATH." >&2; exit 1; }
    for t in {{targets}}; do cargo check --workspace --all-targets --target $t || exit 1; done
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace --exclude rmstsc-session
    cargo test -p rmstsc-session --lib --test supervisor

e2e:
    cargo test -p rmstsc-session --test e2e_reconnect -- --test-threads=1
