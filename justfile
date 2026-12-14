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
