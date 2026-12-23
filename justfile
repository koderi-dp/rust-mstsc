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
    cargo test -p rmstsc-session --lib --test supervisor --test framebuffer --test quic_gate
    cargo test -p rmstsc-server --lib --bins

e2e:
    cargo test -p rmstsc-session --test e2e_reconnect --test e2e_input --test own_transport -- --test-threads=1
    cargo test -p rmstsc-server --test e2e_server --test e2e_quic --test e2e_own_transport --test e2e_pause --test e2e_wire_input --test e2e_frames -- --test-threads=1

# The measurement under loss (plan 7): the ignored tests of e2e_loss.rs, one at a time, in a
# release build unless other cargo flags are given (`just loss ""` for a debug build). The whole
# output goes to target/loss.log; the table of its rows is printed at the end.
# RMSTSC_LOSS_SECONDS shortens each run (30 s by default).
loss *flags="--release":
    set -o pipefail; cargo test {{flags}} -p rmstsc-server --test e2e_loss -- --ignored --test-threads=1 --nocapture 2>&1 | tee target/loss.log
    @echo "| Transport | RTT ms | Screen | Loss | Frames/s | Age p50 | Age p95 | Added p50 | Added p95 | Wait behind p95 | Wait behind max | Key p50 | Key p95 | Picture kbit/s | Down kbit/s (relay) | Datagrams lost/relayed | Notes |"
    @echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
    @grep -o 'LOSS|.*' target/loss.log | sed 's/^LOSS|/|/'

# The test machine for tests that need SYSTEM (plan 6): key login as Administrator over Windows'
# OpenSSH; its remote shell is cmd.
nuck10 := "Administrator@nuck10"
nuck10_key := "~/.ssh/nuck10_admin_ed25519"
nuck10_dir := 'C:\rmstsc-systemtest'

# The launch and agent tests need a user logged on at nuck10's console; one platform test installs,
# runs and removes a temporary service (rmstsc-systemtest-<pid>).
# Tests that need SYSTEM in session 0 (`#[ignore]`d under `just test`) on nuck10, which is x64:
# builds the unit-test binaries of rmstsc-platform and rmstsc-server and the rmstsc-server program
# for x64, copies them there (the program beside the test binaries, for the agent test), runs the
# tests whose names contain `filter` with `--ignored` from a one-off scheduled task as SYSTEM,
# platform's first, copies the output back and fails if either failed.
[windows]
[script("C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail")]
system-test filter="system_tests::":
    key="{{nuck10_key}}"; key="${key/#\~/$HOME}"
    opts=(-i "$key" -o PreferredAuthentications=publickey -o BatchMode=yes)
    remote() { C:/Windows/System32/OpenSSH/ssh.exe "${opts[@]}" "{{nuck10}}" "$@"; }
    copy() { C:/Windows/System32/OpenSSH/scp.exe "${opts[@]}" "$@"; }
    dir='{{nuck10_dir}}'; task=rmstsc-systemtest; work=$(mktemp -d)
    # The x64 executables, found in cargo's messages: an artifact's path to its executable.
    executable() { grep '"reason":"compiler-artifact"' | grep -o "\"executable\":\"[^\"]*$1[^\"]*\"" | tail -1 \
        | sed 's/^"executable":"//; s/"$//; s/\\\\/\//g'; }
    exe=$(cargo test -p rmstsc-platform --lib --no-run --target x86_64-pc-windows-msvc --message-format=json | executable rmstsc_platform)
    [ -n "$exe" ] || { echo "error: cargo named no test executable for rmstsc-platform" >&2; exit 1; }
    server_tests=$(cargo test -p rmstsc-server --lib --no-run --target x86_64-pc-windows-msvc --message-format=json | executable rmstsc_server)
    [ -n "$server_tests" ] || { echo "error: cargo named no test executable for rmstsc-server" >&2; exit 1; }
    server=$(cargo build -p rmstsc-server --bin rmstsc-server --target x86_64-pc-windows-msvc --message-format=json | executable rmstsc-server.exe)
    [ -n "$server" ] || { echo "error: cargo named no executable for the rmstsc-server program" >&2; exit 1; }
    # What the task runs: the marker variable lets the launch tests check that no variable of the
    # parent reaches a started program; the exit code is written last, by rename, when done.
    printf '%s\r\n' '@echo off' 'set RMSTSC_SYSTEM_TEST=1' "cd /d $dir" \
        'rmstsc-platform-tests.exe --ignored --test-threads=1 {{filter}} > output.txt 2>&1' \
        'set code=%ERRORLEVEL%' \
        'rmstsc-server-tests.exe --ignored --test-threads=1 {{filter}} >> output.txt 2>&1' \
        'if not %ERRORLEVEL% == 0 set code=%ERRORLEVEL%' \
        '> exitcode.tmp echo %code%' 'move /y exitcode.tmp exitcode.txt > nul' > "$work/run.cmd"
    remote "if not exist $dir mkdir $dir"
    remote "del /q $dir\\output.txt $dir\\exitcode.txt $dir\\exitcode.tmp 2> nul & exit 0"
    copy "$exe" "{{nuck10}}:${dir//\\//}/rmstsc-platform-tests.exe"
    copy "$server_tests" "{{nuck10}}:${dir//\\//}/rmstsc-server-tests.exe"
    copy "$server" "{{nuck10}}:${dir//\\//}/rmstsc-server.exe"
    copy "$work/run.cmd" "{{nuck10}}:${dir//\\//}/run.cmd"
    trap 'remote "schtasks /delete /tn $task /f > nul 2>&1 & exit 0" || true; rm -rf "$work"' EXIT
    remote "schtasks /create /tn $task /ru SYSTEM /rl HIGHEST /sc once /st 00:00 /tr $dir\\run.cmd /f"
    remote "schtasks /run /tn $task"
    for _ in $(seq 1 300); do
        remote "if exist $dir\\exitcode.txt (exit 0) else (exit 1)" && break
        sleep 2
    done
    remote "if exist $dir\\exitcode.txt (exit 0) else (exit 1)" || { echo "error: the tests did not finish within 10 minutes" >&2; exit 1; }
    copy "{{nuck10}}:${dir//\\//}/output.txt" "$work/output.txt"
    cat "$work/output.txt"
    code=$(remote "type $dir\\exitcode.txt" | tr -d '\r\n ')
    [ "$code" = 0 ] || { echo "error: the SYSTEM tests failed on nuck10 (exit code $code)" >&2; exit 1; }

# Run the windowed client, for example: just gui <host> --user <name>
gui *args:
    cargo run -p rmstsc-gui -- {{args}}

# Cargo never removes old build output, so `target` only grows (it reached 360 GB once). This
# deletes what was not used for `days` days in every worktree of this repository and in the fork's
# clones. Needs `cargo install cargo-sweep`. `just sweep 0 --dry-run` shows what a full sweep
# would free without deleting.
ironrdp_work_clone := env("RMSTSC_IRONRDP_WORK_CLONE", "C:/source/projects/Iron-rdp")
short_targets := env("RMSTSC_SHORT_TARGETS", "C:/rt")

sweep days="3" *flags:
    #!/usr/bin/env bash
    set -eu
    cargo sweep --version >/dev/null 2>&1 || { echo "error: cargo-sweep is not installed (cargo install cargo-sweep --locked)" >&2; exit 1; }
    {
      git worktree list --porcelain | sed -n 's/^worktree //p'
      echo "{{ironrdp_clone}}"
      echo "{{ironrdp_work_clone}}"
      git -C "{{ironrdp_work_clone}}" worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p'
    } | sort -u | while IFS= read -r dir; do
      [ -d "$dir/target" ] || continue
      echo "== $dir"
      cargo sweep --time {{days}} {{flags}} "$dir"
    done
    # Short build folders for worktrees whose own path is too long (see CLAUDE.md): whole
    # folders, removed once nothing in them was written for `days` days.
    for dir in "{{short_targets}}"/*/; do
      [ -f "$dir/CACHEDIR.TAG" ] || continue
      if [ -z "$(find "$dir" -maxdepth 2 -mtime -{{days}} -print -quit)" ]; then
        echo "== $dir: unused for {{days}} days"
        case " {{flags}} " in *" --dry-run "*|*" -d "*) ;; *) rm -rf -- "$dir" ;; esac
      fi
    done

# The parts a Windows-sessions install needs besides the program (plan 6): IronRDP's protocol
# provider and its display driver, built for x64 from a clone of our fork. The clone must be
# clean and at the commit this workspace pins, so what is installed is what was reviewed.
ironrdp_clone := env("RMSTSC_IRONRDP_CLONE", "C:/source/projects/irdp-ph")
# SHA-1 thumbprint of the code-signing certificate the driver is signed with. It is looked up in
# the current user's certificate store; its private key never leaves this machine.
driver_cert := env("RMSTSC_DRIVER_CERT", "")
package_dir := "target/windows-sessions"

[windows]
[script("C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail")]
_pinned-clone:
    clone='{{ironrdp_clone}}'
    pin=$(grep -m1 -o 'Iron-rdp", rev = "[0-9a-f]*"' Cargo.toml | grep -o '[0-9a-f]\{40\}')
    [ -n "$pin" ] || { echo "error: no pinned IronRDP commit found in Cargo.toml" >&2; exit 1; }
    git -C "$clone" rev-parse --git-dir >/dev/null 2>&1 || { echo "error: $clone is not a clone of the fork (set RMSTSC_IRONRDP_CLONE)" >&2; exit 1; }
    head=$(git -C "$clone" rev-parse HEAD)
    [ "$head" = "$pin" ] || { echo "error: $clone is at $head, this workspace pins $pin (git -C $clone checkout $pin)" >&2; exit 1; }
    [ -z "$(git -C "$clone" status --porcelain)" ] || { echo "error: $clone has changes that are not committed" >&2; exit 1; }

# IronRDP's protocol provider for x64, to target/windows-sessions.
[windows]
[script("C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail")]
provider: _pinned-clone
    clone='{{ironrdp_clone}}'; out='{{package_dir}}'; target=x86_64-pc-windows-msvc
    (cd "$clone" && env -u CARGO_TARGET_DIR cargo build --locked --release --target $target -p ironrdp-wtsprotocol-provider)
    mkdir -p "$out"
    cp "$clone/target/$target/release/ironrdp_wtsprotocol_provider.dll" "$out/"
    echo "provider: $out/ironrdp_wtsprotocol_provider.dll"

# Needs the Windows Driver Kit (Inf2Cat) and the Windows SDK (signtool). IRONRDP_IDD_LINK=1
# matters: without it the build is a stub that never registers with the driver framework. The
# certificate's public part is put beside the package for `install --trust-driver-certificate`.
# IronRDP's display driver for x64, signed with RMSTSC_DRIVER_CERT, to target/windows-sessions/driver.
[windows]
[script("C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail")]
driver: _pinned-clone
    clone='{{ironrdp_clone}}'; out='{{package_dir}}/driver'; target=x86_64-pc-windows-msvc; cert='{{driver_cert}}'
    [ -n "$cert" ] || { echo "error: set RMSTSC_DRIVER_CERT to the SHA-1 thumbprint of the driver's code-signing certificate" >&2; exit 1; }
    kits="C:/Program Files (x86)/Windows Kits/10/bin"
    inf2cat=$(ls -d "$kits"/10.*/x86/Inf2Cat.exe 2>/dev/null | sort | tail -1)
    [ -n "$inf2cat" ] || { echo "error: Inf2Cat.exe not found under $kits (winget install Microsoft.WindowsWDK.10.0.26100)" >&2; exit 1; }
    case "${PROCESSOR_ARCHITECTURE:-}" in ARM64) host=arm64 ;; *) host=x64 ;; esac
    signtool="$(dirname "$(dirname "$inf2cat")")/$host/signtool.exe"
    [ -f "$signtool" ] || { echo "error: $signtool not found (the Windows SDK's signing tools)" >&2; exit 1; }
    (cd "$clone" && IRONRDP_IDD_LINK=1 env -u CARGO_TARGET_DIR cargo build --locked --release --target $target -p ironrdp-idd)
    rm -rf "$out"; mkdir -p "$out"
    cp "$clone/target/$target/release/ironrdp_idd.dll" "$out/IronRdpIdd.dll"
    cp "$clone/server/termsrv/crates/ironrdp-idd/IronRdpIdd.inf" "$out/"
    win=$(cygpath -w "$out")
    # Git Bash would turn the tools' /options into paths.
    export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
    "$signtool" sign /fd sha256 /sha1 "$cert" "$win\\IronRdpIdd.dll"
    "$inf2cat" "/driver:$win" /os:10_X64
    "$signtool" sign /fd sha256 /sha1 "$cert" "$win\\ironrdpidd.cat"
    powershell.exe -NoProfile -Command "Export-Certificate -Cert Cert:\\CurrentUser\\My\\$cert -FilePath '$win\\rmstsc-driver.cer' -Type CERT | Out-Null"
    echo "driver package: $out"; ls "$out"

# The program, the provider beside it and the signed driver package in `driver`, for x64.
# Everything `rmstsc-server install` expects, in target/windows-sessions.
[windows]
[script("C:/Program Files/Git/bin/bash.exe", "-euo", "pipefail")]
windows-sessions-package: provider driver
    target=x86_64-pc-windows-msvc
    exe=$(cargo build --release --target $target -p rmstsc-server --message-format=json | grep '"reason":"compiler-artifact"' | grep -o '"executable":"[^"]*rmstsc-server[^"]*"' | tail -1 | sed 's/^"executable":"//; s/"$//; s/\\\\/\//g')
    [ -n "$exe" ] || { echo "error: cargo named no rmstsc-server executable" >&2; exit 1; }
    cp "$exe" '{{package_dir}}/'
    echo "package: {{package_dir}}"; ls -R '{{package_dir}}'

# macOS: the client as an application, target/release/rmstsc.app.
[macos]
app:
    crates/rmstsc-gui/macos/bundle.sh
