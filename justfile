set shell := ["bash", "-cu"]

targets := "x86_64-pc-windows-msvc aarch64-pc-windows-msvc"

check:
    for t in {{targets}}; do cargo check --workspace --all-targets --target $t || exit 1; done
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace --exclude rmstsc-session
    cargo test -p rmstsc-session --lib --test supervisor

e2e:
    cargo test -p rmstsc-session --test e2e_reconnect -- --test-threads=1
