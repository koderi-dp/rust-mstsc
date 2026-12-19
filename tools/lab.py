#!/usr/bin/env python3
"""The hand checks against the test host: deploy, service install and uninstall, snapshots,
moving text, the window and headless clients, link cuts, connect times and a limited link.

    python tools/lab.py <subcommand> [options]      (python tools/lab.py <subcommand> --help)

Settings: lab.toml at the repository root (untracked; copy tools/lab.example.toml). The tool
names no machine itself.

How it reaches the test host: Windows OpenSSH (C:\\Windows\\System32\\OpenSSH\\ssh.exe and
scp.exe) with the key from lab.toml; Git Bash's ssh rejects the key. Each remote step is a
PowerShell script sent on ssh's standard input (no length limit, nothing on the command line)
and run by a small bootstrap in Windows PowerShell as the SSH user.

The password: read from the password file (line `pass:...`, default rdp_host.txt at the
repository root) only into RMSTSC_PASSWORD of the client process being started, in a copy of
the environment given to that child alone. It is never printed, logged, written to a file or
passed as an argument, and never set in this process's environment.

The block rules made for a cut are named rmstsc-handcheck-cut-* (group rmstsc-handcheck-cut).
Each subcommand removes them on every way out, Ctrl+C included; a one-shot SYSTEM task on the
test host (rmstsc-handcheck-unblock) removes them too if the laptop never comes back. By hand:
`python tools/lab.py unblock`, or on the test host
    Remove-NetFirewallRule -Group rmstsc-handcheck-cut; Unregister-ScheduledTask rmstsc-handcheck-unblock

Standard library only, Python 3.11 or newer.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import dataclasses
import datetime as dt
import json
import os
import queue
import re
import signal
import subprocess
import sys
import threading
import time
import tomllib
from pathlib import Path
from typing import Callable, Iterable, Sequence

REPO_ROOT = Path(__file__).resolve().parent.parent
SETTINGS_FILE = REPO_ROOT / "lab.toml"
EXAMPLE = "tools/lab.example.toml"
RUNS = REPO_ROOT / "target" / "lab-runs"
SNAPSHOTS = REPO_ROOT / "target" / "lab-snapshots"

SSH_EXE = r"C:\Windows\System32\OpenSSH\ssh.exe"
SCP_EXE = r"C:\Windows\System32\OpenSSH\scp.exe"
CUT_GROUP = "rmstsc-handcheck-cut"
UNBLOCK_TASK = "rmstsc-handcheck-unblock"
UTC = dt.timezone.utc


class LabError(Exception):
    """A failure with a one-line explanation for the operator."""


# --------------------------------------------------------------------------------------------
# Settings


@dataclasses.dataclass(frozen=True)
class Settings:
    host: str  # the name used for SSH
    address: str  # the address the clients connect to
    ssh_user: str
    ssh_key: Path
    test_user: str  # the account the clients log on as
    password_file: Path


REQUIRED_KEYS = ("host", "address", "ssh_user", "ssh_key", "test_user")


def load_settings(path: Path | None = None, repo_root: Path | None = None) -> Settings:
    """Reads lab.toml. A missing file or key is a LabError naming the example file."""
    path = Path(path) if path is not None else SETTINGS_FILE
    root = Path(repo_root) if repo_root is not None else REPO_ROOT
    try:
        with open(path, "rb") as f:
            data = tomllib.load(f)
    except FileNotFoundError:
        raise LabError(f"{path} is missing: copy {EXAMPLE} to lab.toml at the repository root and fill it in") from None
    except tomllib.TOMLDecodeError as e:
        raise LabError(f"{path} is not valid TOML ({e}); compare it with {EXAMPLE}") from None
    for key in REQUIRED_KEYS:
        if not isinstance(data.get(key), str) or not data[key].strip():
            raise LabError(f"{path} lacks the key '{key}' (see {EXAMPLE})")
    password_file = Path(os.path.expanduser(data.get("password_file", "rdp_host.txt")))
    if not password_file.is_absolute():
        password_file = root / password_file
    return Settings(
        host=data["host"],
        address=data["address"],
        ssh_user=data["ssh_user"],
        ssh_key=Path(os.path.expanduser(data["ssh_key"])),
        test_user=data["test_user"],
        password_file=password_file,
    )


@dataclasses.dataclass(frozen=True)
class Mode:
    title: str
    tcp_port: int
    quic_port: int
    log: str
    cert: str


def mode_config(mode: str, settings: Settings) -> Mode:
    """Where each server mode listens and logs. The QUIC port is the RDP port plus 1000 in both."""
    if mode == "standalone":
        return Mode(
            "Standalone", 3390, 4390, r"C:\rmstsc\server-test.log",
            "C:\\Users\\" + settings.test_user + r"\AppData\Local\rmstsc-server\server-cert.pem",
        )
    if mode == "service":
        return Mode("Service", 3391, 4391, r"C:\ProgramData\rmstsc-server\service.log", r"C:\ProgramData\rmstsc-server\server-cert.pem")
    raise LabError(f"unknown mode {mode}")


# --------------------------------------------------------------------------------------------
# Reaching the test host

PRELUDE = "$ProgressPreference = 'SilentlyContinue'\n$ErrorActionPreference = 'Stop'\n"
BOOTSTRAP = (
    "$ProgressPreference = 'SilentlyContinue'; $s = [Console]::In.ReadToEnd(); try { & ([scriptblock]::Create($s)) } "
    "catch { [Console]::Error.WriteLine($_.ToString()); exit 1 }; exit 0"
)


def ps_literal(value: str) -> str:
    """A PowerShell single-quoted literal of value, for values put into a script run on the test host.
    PowerShell also takes the typographic single quotes as quotes, so those are doubled too."""
    return "'" + re.sub("(['\u2018\u2019\u201a\u201b])", r"\1\1", str(value)) + "'"


def fill(template: str, **values: object) -> str:
    """Puts values into a remote script at its <<NAME>> marks (PowerShell is full of braces)."""
    for name, value in values.items():
        mark = f"<<{name}>>"
        if mark not in template:
            raise AssertionError(f"no mark {mark}")
        template = template.replace(mark, str(value))
    left = re.search(r"<<[A-Z_]+>>", template)
    if left:
        raise AssertionError(f"unfilled mark {left.group(0)}")
    return template


def encoded_bootstrap() -> str:
    return base64.b64encode(BOOTSTRAP.encode("utf-16-le")).decode("ascii")


def run_command(args: Sequence[str], stdin: bytes | None = None, *, shielded: bool = False) -> tuple[int, bytes]:
    """Runs ssh or scp: the only place the tool talks to the test host (tests replace it).
    Standard error goes straight to the console. shielded: the child does not get Ctrl+C,
    for the clean-up steps."""
    flags = subprocess.CREATE_NEW_PROCESS_GROUP if (shielded and os.name == "nt") else 0
    try:
        done = subprocess.run(
            list(args), input=stdin, stdin=None if stdin is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE, creationflags=flags,
        )
    except FileNotFoundError:
        raise LabError(f"{args[0]} was not found") from None
    return done.returncode, done.stdout


def decode_output(data: bytes) -> list[str]:
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        text = data.decode("oem" if os.name == "nt" else "latin-1", errors="replace")
    return text.splitlines()


def remote(settings: Settings, script: str, allow_failure: bool = False, shielded: bool = False) -> list[str]:
    """Runs script in Windows PowerShell on the test host as the SSH user; returns its output lines.
    A failure in it (or a non-zero exit) raises unless allow_failure."""
    command = [
        SSH_EXE, "-i", str(settings.ssh_key),
        "-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
        f"{settings.ssh_user}@{settings.host}",
        f"powershell -NoProfile -NonInteractive -EncodedCommand {encoded_bootstrap()}",
    ]
    code, out = run_command(command, (PRELUDE + script + "\n").encode("utf-8"), shielded=shielded)
    if code != 0 and not allow_failure:
        raise LabError(f"the command on the test host failed (exit {code}); its error is printed above")
    return decode_output(out)


def remote_print(settings: Settings, script: str, allow_failure: bool = False) -> list[str]:
    lines = remote(settings, script, allow_failure)
    for line in lines:
        say(line)
    return lines


def copy_to_host(settings: Settings, local: Path, remote_path: str, recurse: bool = False) -> None:
    """Copies a local file (or folder) to the test host (remote path with forward slashes, no spaces)."""
    flags = ["-i", str(settings.ssh_key), "-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes", "-q"]
    if recurse:
        flags.append("-r")
    code, out = run_command([SCP_EXE, *flags, str(local), f"{settings.ssh_user}@{settings.host}:{remote_path}"])
    for line in decode_output(out):
        say(line)
    if code != 0:
        raise LabError(f"scp of {local} to the test host failed (exit {code})")


def say(line: object = "") -> None:
    print(line, flush=True)


@contextlib.contextmanager
def no_interrupt():
    """Holds Ctrl+C off while a clean-up step runs; a Ctrl+C meanwhile is raised afterwards."""
    if threading.current_thread() is not threading.main_thread():
        yield
        return
    pressed = []
    previous = signal.signal(signal.SIGINT, lambda *_: pressed.append(True))
    try:
        yield
    finally:
        signal.signal(signal.SIGINT, previous)
    if pressed:
        raise KeyboardInterrupt


# --------------------------------------------------------------------------------------------
# The password and the clients


def read_password(path: Path) -> str:
    """The test account's password from the password file. Only for start_with_password; never print it."""
    path = Path(path)
    try:
        text = path.read_text(encoding="utf-8-sig")
    except FileNotFoundError:
        raise LabError(f"{path.name} is missing in {path.parent}") from None
    for line in re.split(r"\r\n|\r|\n", text):
        colon = line.find(":")
        if colon > 0 and line[:colon].strip() == "pass":
            return line[colon + 1:]
    raise LabError(f"{path.name} has no 'pass:' line")


def start_with_password(
    exe: str | Path, arguments: Sequence[str], stderr_path: Path, stdout_path: Path,
    password_file: Path, window: bool = False,
) -> subprocess.Popen:
    """Starts exe with arguments and the password in RMSTSC_PASSWORD of the child only."""
    env = dict(os.environ)
    env["RMSTSC_PASSWORD"] = read_password(password_file)
    flags = subprocess.CREATE_NEW_CONSOLE if (window and os.name == "nt") else 0
    try:
        with open(stderr_path, "wb") as err, open(stdout_path, "wb") as out:
            return subprocess.Popen(
                [str(exe), *[str(a) for a in arguments]], env=env, stdin=subprocess.DEVNULL,
                stdout=out, stderr=err, creationflags=flags,
            )
    finally:
        env.clear()
        del env


def stop_process(process: subprocess.Popen | None, note: str | None = None) -> None:
    if process is not None and process.poll() is None:
        process.kill()
        process.wait()
        if note:
            say(note)


def laptop_exe(name: str) -> Path:
    """A program built on the laptop: target\\release\\<name>.exe, else target\\debug\\<name>.exe."""
    for build in ("release", "debug"):
        path = REPO_ROOT / "target" / build / f"{name}.exe"
        if path.exists():
            return path
    package = "rmstsc-chaos" if name == "rmstsc-chaos-relay" else name
    raise LabError(f"{name}.exe is not built: cargo build --release -p {package}")


def server_fingerprint(settings: Settings, mode: str) -> str:
    """The SHA-256 fingerprint of the server's certificate (64 lower-case hex digits), read on the test host."""
    cert = mode_config(mode, settings).cert
    lines = remote(settings, fill(r"""$c = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 <<CERT>>
$h = [System.Security.Cryptography.SHA256]::Create().ComputeHash($c.RawData)
-join ($h | ForEach-Object { $_.ToString('x2') })""", CERT=ps_literal(cert)))
    fingerprint = (lines[-1] if lines else "").strip()
    if not re.fullmatch(r"[0-9a-f]{64}", fingerprint):
        raise LabError(f"no certificate fingerprint for {mode_config(mode, settings).title} ({cert})")
    return fingerprint


def new_run_folder(what: str) -> Path:
    """A new folder for one run's files: target\\lab-runs\\<time>-<what>."""
    path = RUNS / f"{dt.datetime.now():%Y%m%d-%H%M%S}-{what}"
    path.mkdir(parents=True, exist_ok=True)
    return path


def client_arguments(
    settings: Settings, mode: str, fingerprint: str, metrics: Path | str, duration: int,
    target_host: str | None = None, port: int = 0, quic_port: int = 0, no_own_transport: bool = False,
) -> list[str]:
    """The headless client's arguments for a run against the test host (or a relay on the laptop)."""
    if port == 0:
        port = mode_config(mode, settings).tcp_port
    args = [
        target_host or settings.address, "--port", str(port), "--user", settings.test_user,
        "--cert-sha256", fingerprint, "--metrics", str(metrics), "--duration", str(duration), "--h264", "--log-graphics",
    ]
    if no_own_transport:
        args.append("--no-own-transport")
    else:
        args.append("--own-transport")
        if quic_port != 0:
            args += ["--quic-port", str(quic_port)]
    return args


# --------------------------------------------------------------------------------------------
# The clients' logs and the figures


@dataclasses.dataclass(frozen=True)
class LogLine:
    time: dt.datetime  # UTC
    level: str
    text: str


ANSI = re.compile(r"\x1b\[[0-9;]*m")
LOG_LINE = re.compile(r"^(\d{4}-\d\d-\d\dT[\d:.]+Z)\s+(\w+)\s+(.*)$")


def parse_log_time(stamp: str) -> dt.datetime | None:
    m = re.fullmatch(r"(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)(?:\.(\d+))?Z", stamp)
    if not m:
        return None
    fraction = (m.group(7) or "").ljust(6, "0")[:6]
    try:
        return dt.datetime(*(int(m.group(i)) for i in range(1, 7)), int(fraction), tzinfo=UTC)
    except ValueError:
        return None


def parse_client_log(raw_lines: Iterable[str]) -> list[LogLine]:
    """One entry per line of our clients' log: its time (UTC), level and text. ANSI colours removed."""
    result = []
    for raw in raw_lines:
        m = LOG_LINE.match(ANSI.sub("", raw))
        if m:
            when = parse_log_time(m.group(1))
            if when is not None:
                result.append(LogLine(when, m.group(2), m.group(3)))
    return result


def read_client_log(path: Path) -> list[LogLine]:
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return []
    return parse_client_log(text.splitlines())


def has(pattern: str, text: str) -> bool:
    """PowerShell's -match: a regular expression, case-insensitive."""
    return re.search(pattern, text, re.IGNORECASE) is not None


def find_after(lines: Sequence[LogLine], when: dt.datetime | None, pattern: str) -> dt.datetime | None:
    """The time of the first log line at or after when that matches pattern (None if none)."""
    if when is None:
        return None
    for line in lines:
        if line.time >= when and has(pattern, line.text):
            return line.time
    return None


def wait_connected(process: subprocess.Popen, log: Path, seconds: int = 30) -> bool:
    """Waits until the client's log says "connected" (True) or the process ends or seconds pass."""
    until = time.monotonic() + seconds
    while time.monotonic() < until and process.poll() is None:
        if any(has(r"\bconnected$", line.text) for line in read_client_log(log)):
            return True
        time.sleep(0.25)
    return False


def median(values: Sequence[float]):
    """The median of a list of numbers ('' for none)."""
    if not values:
        return ""
    s = sorted(float(v) for v in values)
    n = len(s)
    return s[(n - 1) // 2] if n % 2 == 1 else (s[n // 2 - 1] + s[n // 2]) / 2


def fmt_n(value, digits: int) -> str:
    """.NET's {0:N<digits>} in the invariant culture; '' for none."""
    if value is None or value == "":
        return ""
    return f"{float(value):,.{digits}f}"


def format_seconds(start: dt.datetime | None, end: dt.datetime | None) -> str:
    """Seconds between two UTC times, one decimal ('-' when either is missing)."""
    if start is None or end is None:
        return "-"
    return f"{fmt_n((end - start).total_seconds(), 1)} s"


def ps_str(value) -> str:
    """A value as PowerShell prints it in a string: whole numbers without '.0', lists joined by ', '."""
    if value is None:
        return ""
    if isinstance(value, bool):
        return str(value)
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    if isinstance(value, (list, tuple)):
        return ", ".join(ps_str(v) for v in value)
    return str(value)


def fmt_time(when: dt.datetime, digits: int) -> str:
    """HH:mm:ss with digits of the fraction, cut off rather than rounded (.NET's 'f')."""
    text = when.strftime("%H:%M:%S")
    return text + "." + f"{when.microsecond:06d}"[:digits] if digits else text


def round_trip_time(when: dt.datetime) -> str:
    """.NET's round-trip format ('o') of a UTC time."""
    return when.strftime("%Y-%m-%dT%H:%M:%S.") + f"{when.microsecond:06d}0Z"


def utc_now() -> dt.datetime:
    return dt.datetime.now(UTC)


def read_metrics(path: Path) -> dict | None:
    try:
        return json.loads(Path(path).read_text(encoding="utf-8-sig"))
    except FileNotFoundError:
        return None


def metric(metrics: dict, name: str) -> str:
    return ps_str(metrics.get(name))


def write_lines(path: Path, lines: Iterable[object]) -> None:
    lines = [str(line) for line in lines]
    Path(path).write_text("".join(line + "\n" for line in lines), encoding="utf-8")


def exit_code(process: subprocess.Popen | None) -> str:
    return "" if process is None or process.returncode is None else str(process.returncode)


# --------------------------------------------------------------------------------------------
# Cutting the server's ports


def block_script(tcp: Sequence[int], udp: Sequence[int], watchdog_seconds: int) -> str:
    """The remote script that blocks the given ports both ways (block rules win over allow rules)
    and schedules their removal on the test host itself after watchdog_seconds."""
    rules = []
    for direction in ("Inbound", "Outbound"):
        short = "In" if direction == "Inbound" else "Out"
        for protocol, ports in (("TCP", tcp), ("UDP", udp)):
            if ports:
                name = f"rmstsc-handcheck-cut-{short}-{protocol}"
                rules.append(
                    f"New-NetFirewallRule -Name '{name}' -DisplayName '{name}' -Group '{CUT_GROUP}' -Direction {direction} "
                    f"-Action Block -Protocol {protocol} -LocalPort {','.join(str(p) for p in ports)} | Out-Null"
                )
    remove = (
        f"Remove-NetFirewallRule -Group '{CUT_GROUP}' -ErrorAction SilentlyContinue; "
        f"Unregister-ScheduledTask -TaskName '{UNBLOCK_TASK}' -Confirm:$false -ErrorAction SilentlyContinue"
    )
    argument = ps_literal(f'-NoProfile -NonInteractive -Command "{remove}"')
    return fill(r"""if (Get-NetFirewallRule -Group '<<GROUP>>' -ErrorAction SilentlyContinue) { throw 'block rules of an earlier run are still there: run python tools/lab.py unblock' }
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument <<ARGUMENT>>
$trigger = New-ScheduledTaskTrigger -Once -At (Get-Date).AddSeconds(<<SECONDS>>)
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName '<<TASK>>' -Action $action -Trigger $trigger -Principal $principal -Force | Out-Null
<<RULES>>""", GROUP=CUT_GROUP, ARGUMENT=argument, SECONDS=int(watchdog_seconds), TASK=UNBLOCK_TASK, RULES="\n".join(rules))


def block_server_ports(settings: Settings, tcp: Sequence[int] = (), udp: Sequence[int] = (), *, watchdog_seconds: int) -> dt.datetime:
    """Blocks the ports on the test host; returns the UTC time on the laptop when the rules were in place."""
    remote(settings, block_script(tcp, udp, watchdog_seconds))
    return utc_now()


def unblock_server_ports(settings: Settings) -> dt.datetime:
    """Removes the block rules and the watchdog task (Ctrl+C held off meanwhile). Returns the UTC
    time on the laptop afterwards."""
    with no_interrupt():
        remote(
            settings,
            f"Remove-NetFirewallRule -Group '{CUT_GROUP}' -ErrorAction SilentlyContinue; "
            f"Unregister-ScheduledTask -TaskName '{UNBLOCK_TASK}' -Confirm:$false -ErrorAction SilentlyContinue",
            allow_failure=True, shielded=True,
        )
    return utc_now()


def remote_file_length(settings: Settings, path: str) -> int:
    """The length of a file on the test host (0 if absent), to read only what a run appends."""
    p = ps_literal(path)
    lines = remote(settings, f"if (Test-Path -LiteralPath {p}) {{ (Get-Item -LiteralPath {p}).Length }} else {{ 0 }}")
    try:
        return int(lines[-1].strip()) if lines else 0
    except ValueError:
        return 0


def read_remote_file_from(settings: Settings, path: str, offset: int) -> list[str]:
    """What was appended to a file on the test host since offset (read while the server keeps it open)."""
    return remote(settings, fill(r"""if (-not (Test-Path -LiteralPath <<P>>)) { return }
$f = [System.IO.File]::Open(<<P>>, 'Open', 'Read', 'ReadWrite')
try {
    if ($f.Length -lt <<OFFSET>>) { $f.Position = 0 } else { $f.Position = <<OFFSET>> }
    (New-Object System.IO.StreamReader($f)).ReadToEnd()
} finally { $f.Dispose() }""", P=ps_literal(path), OFFSET=int(offset)), allow_failure=True)


def dotnet_ticks(when: dt.datetime) -> int:
    """.NET ticks (100 ns since 0001-01-01) of a UTC time."""
    delta = when - dt.datetime(1, 1, 1, tzinfo=UTC)
    return (delta.days * 86_400 + delta.seconds) * 10_000_000 + delta.microseconds * 10


def session_events(settings: Settings, since: dt.datetime) -> list[str]:
    """Windows' own log of session logons and reconnections since `since` (local time on the test host)."""
    return remote(settings, fill(r"""$since = [DateTime]::new([long]<<TICKS>>, [DateTimeKind]::Utc).ToLocalTime()
Get-WinEvent -FilterHashtable @{ LogName = 'Microsoft-Windows-TerminalServices-LocalSessionManager/Operational'; StartTime = $since } -ErrorAction SilentlyContinue |
    Sort-Object TimeCreated | ForEach-Object { '{0:HH:mm:ss.fff} id={1} {2}' -f $_.TimeCreated, $_.Id, (($_.Message -split "`n")[0].Trim()) }""",
        TICKS=dotnet_ticks(since)), allow_failure=True)


def console_pattern(user: str, tail: str) -> str:
    """The regular expression for the test account's console line of `query session`."""
    return r"^\s*>?console\s+" + re.escape(user) + tail


# --------------------------------------------------------------------------------------------
# deploy


DEPLOY_RULE = "rmstsc-server-test-QUIC-In"

DEPLOY_STOP = r"""if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { throw 'the service rmstsc-server is installed: uninstall it first (python tools/lab.py service-uninstall)' }
Get-Process -Name rmstsc-server -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 5"""

DEPLOY_START = r"""$sessions = (query session | Out-String)
if ($sessions -notmatch <<CONSOLE>>) { <<WARNING>> }
Start-ScheduledTask -TaskName rmstsc-server-test
Start-Sleep -Seconds 4
Get-Content -LiteralPath C:\rmstsc\server-test.log -ErrorAction SilentlyContinue | Select-Object -First 25"""

DEPLOY_RESTORE = r"""if (-not (Test-Path -LiteralPath C:\rmstsc\before-plan7\rmstsc-server.exe)) { throw 'nothing to restore: C:\rmstsc\before-plan7 is missing' }
<<STOP>>
Copy-Item -LiteralPath C:\rmstsc\before-plan7\rmstsc-server.exe, C:\rmstsc\before-plan7\start-server.cmd -Destination C:\rmstsc -Force
Remove-NetFirewallRule -Name '<<RULE>>' -ErrorAction SilentlyContinue
'restored C:\rmstsc\rmstsc-server.exe and start-server.cmd; rule <<RULE>> removed'
<<START>>"""

DEPLOY_KEEP = r"""New-Item -ItemType Directory -Force -Path C:\rmstsc\before-plan7 | Out-Null
foreach ($f in 'rmstsc-server.exe', 'start-server.cmd') {
    if (-not (Test-Path -LiteralPath "C:\rmstsc\before-plan7\$f")) { Copy-Item -LiteralPath "C:\rmstsc\$f" -Destination C:\rmstsc\before-plan7 }
}
<<STOP>>"""

DEPLOY_CONFIGURE = r"""$cmd = "@echo off`r`nC:\rmstsc\rmstsc-server.exe --own-transport --quic-port <<QUIC>> > C:\rmstsc\server-test.log 2>&1`r`n"
[System.IO.File]::WriteAllText('C:\rmstsc\start-server.cmd', $cmd, [System.Text.Encoding]::ASCII)
if (-not (Get-NetFirewallRule -Name '<<RULE>>' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name '<<RULE>>' -DisplayName '<<RULE>>' -Direction Inbound -Action Allow -Protocol UDP -LocalPort <<QUIC>> | Out-Null
    'rule <<RULE>> added (inbound UDP <<QUIC>>)'
}
<<START>>"""


def deploy_start_script(settings: Settings) -> str:
    user = settings.test_user
    return fill(
        DEPLOY_START,
        CONSOLE=ps_literal("(?m)" + console_pattern(user, r"\s")),
        WARNING=ps_literal(f"warning: {user} is not at the console; the server will not capture (see the checklist)"),
    )


def cmd_deploy(args: argparse.Namespace) -> int:
    settings = load_settings()
    start = deploy_start_script(settings)
    if args.restore:
        remote_print(settings, fill(DEPLOY_RESTORE, STOP=DEPLOY_STOP, RULE=DEPLOY_RULE, START=start))
        return 0
    exe = REPO_ROOT / "target" / "x86_64-pc-windows-msvc" / "release" / "rmstsc-server.exe"
    if not args.skip_build:
        build = subprocess.run(["cargo", "build", "--release", "-p", "rmstsc-server", "--target", "x86_64-pc-windows-msvc"], cwd=REPO_ROOT)
        if build.returncode != 0:
            raise LabError("the build failed")
    if not exe.exists():
        raise LabError(f"not built: {exe}")
    remote_print(settings, fill(DEPLOY_KEEP, STOP=DEPLOY_STOP))
    copy_to_host(settings, exe, "C:/rmstsc/rmstsc-server.exe")
    quic = mode_config("standalone", settings).quic_port
    remote_print(settings, fill(DEPLOY_CONFIGURE, QUIC=quic, RULE=DEPLOY_RULE, START=start))
    return 0


# --------------------------------------------------------------------------------------------
# snapshot and compare


DUMP_KEY = r"""function Write-Key([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { "ABSENT $Path"; return }
    try { $key = Get-Item -LiteralPath $Path } catch { "DENIED $Path"; return }
    "[$($key.Name)]"
    foreach ($n in ($key.GetValueNames() | Sort-Object)) {
        $v = $key.GetValue($n, $null, 'DoNotExpandEnvironmentNames')
        if ($v -is [byte[]]) { $v = ($v | ForEach-Object { $_.ToString('x2') }) -join '' }
        elseif ($v -is [array]) { $v = $v -join '|' }
        '  {0} ({1}) = {2}' -f $n, $key.GetValueKind($n), $v
    }
    $children = @()
    try { $children = @(Get-ChildItem -LiteralPath $Path | Sort-Object PSChildName) } catch { "  DENIED children of $Path" }
    foreach ($c in $children) { Write-Key $c.PSPath }
}"""

DUMP_DIR = r"""function Write-Dir([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { "ABSENT $Path"; return }
    "DIR $Path"
    "  SDDL $((Get-Acl -LiteralPath $Path).Sddl)"
    Get-ChildItem -LiteralPath $Path -Recurse -Force | Sort-Object FullName | ForEach-Object {
        $relative = $_.FullName.Substring($Path.Length)
        if ($_.PSIsContainer) { "  $relative\" } else { '  {0} {1}' -f $relative, $_.Length }
    }
}"""

SNAPSHOT_ITEMS: dict[str, str] = {
    "01-winstations.txt": DUMP_KEY + "\nWrite-Key 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\Terminal Server\\WinStations'",
    "02-termservice.txt": DUMP_KEY + "\nWrite-Key 'HKLM:\\SYSTEM\\CurrentControlSet\\Services\\TermService'",
    "03-provider-class.txt": DUMP_KEY + "\nWrite-Key 'HKLM:\\SOFTWARE\\Classes\\CLSID\\{89C7ED1E-25E5-4B15-8F52-AE6DF4A5CEAF}'",
    "04-driver-store.txt": "pnputil /enum-drivers",
    "05-services.txt": r"Get-Service | ForEach-Object { '{0} | {1}' -f ($_.Name -replace '_[0-9a-f]{4,8}$', '_<user>'), $_.StartType } | Sort-Object -Unique",
    "06-firewall-rules.txt": r"Get-NetFirewallRule | ForEach-Object { '{0} | {1} | {2} | {3} | {4}' -f $_.Name, $_.DisplayName, $_.Enabled, $_.Direction, $_.Action } | Sort-Object",
    "07-cert-root.txt": r"Get-ChildItem Cert:\LocalMachine\Root | ForEach-Object { '{0} {1}' -f $_.Thumbprint, $_.Subject } | Sort-Object",
    "08-cert-trustedpublisher.txt": r"Get-ChildItem Cert:\LocalMachine\TrustedPublisher | ForEach-Object { '{0} {1}' -f $_.Thumbprint, $_.Subject } | Sort-Object",
    "09-dir-ironrdpdisplay.txt": DUMP_DIR + "\nWrite-Dir 'C:\\ProgramData\\IronRDPDisplay'",
    "10-dir-programdata.txt": DUMP_DIR + "\nWrite-Dir 'C:\\ProgramData\\rmstsc-server'",
    "11-sas-policy.txt": r"$p = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -Name SoftwareSASGeneration -ErrorAction SilentlyContinue; if ($p) { 'SoftwareSASGeneration = ' + $p.SoftwareSASGeneration } else { 'SoftwareSASGeneration absent' }",
    "12-rmstsc-rules.txt": r"Get-NetFirewallRule | Where-Object { $_.Name -like '*rmstsc*' -or $_.DisplayName -like '*rmstsc*' } | ForEach-Object { $f = $_ | Get-NetFirewallPortFilter; '{0} | {1} | {2} | {3} | {4} | {5} {6}' -f $_.Name, $_.DisplayName, $_.Enabled, $_.Direction, $_.Action, $f.Protocol, ($f.LocalPort -join ',') } | Sort-Object",
    "13-dir-program.txt": DUMP_DIR + "\nWrite-Dir 'C:\\Program Files\\rmstsc-server'",
    "info-sessions.txt": "query session | Out-String",
    "info-tasks.txt": r"Get-ScheduledTask | Where-Object { $_.TaskName -like 'rmstsc*' } | ForEach-Object { '{0} {1}' -f $_.TaskName, $_.State } | Sort-Object",
}

SNAPSHOT_NAME = re.compile(r"^[A-Za-z0-9._-]+$")


def take_snapshot(settings: Settings, name: str, force: bool = False) -> Path:
    folder = SNAPSHOTS / name
    if folder.exists() and not force:
        raise LabError(f"snapshot '{name}' exists already ({folder}); pick another name or pass --force")
    folder.mkdir(parents=True, exist_ok=True)
    for file, script in SNAPSHOT_ITEMS.items():
        lines = remote(settings, script)
        write_lines(folder / file, lines)
        say(f"{file:<32} {len(lines):>6} lines")
    write_lines(folder / "taken.txt", [f"taken {round_trip_time(utc_now())} (laptop, UTC)"])
    say(f"snapshot: {folder}")
    return folder


def cmd_snapshot(args: argparse.Namespace) -> int:
    take_snapshot(load_settings(), args.name, args.force)
    return 0


def resolve_snapshot(name_or_path: str, root: Path) -> Path:
    path = Path(name_or_path) if Path(name_or_path).exists() else root / name_or_path
    if not path.exists():
        raise LabError(f"no snapshot '{name_or_path}' ({path})")
    return path.resolve()


def read_snapshot_lines(path: Path) -> list[str]:
    return re.split(r"\r\n|\r|\n", path.read_text(encoding="utf-8-sig", errors="replace").removesuffix("\n").removesuffix("\r")) if path.stat().st_size else []


def multiset_diff(left: list[str], right: list[str]) -> list[tuple[str, str]]:
    """Lines only after ('>') then lines only before ('<'), each in its order, case-sensitive:
    what Compare-Object with a full sync window reported."""
    remaining: dict[str, int] = {}
    for line in left:
        remaining[line] = remaining.get(line, 0) + 1
    after_only = []
    for line in right:
        if remaining.get(line, 0) > 0:
            remaining[line] -= 1
        else:
            after_only.append((">", line))
    before_only = []
    for line in left:
        if remaining.get(line, 0) > 0:
            remaining[line] -= 1
            before_only.append(("<", line))
    return after_only + before_only


def compare_snapshots(before: str, after: str, max_lines: int = 25, root: Path | None = None) -> tuple[list[str], int]:
    """Per comparison SAME or the lines that differ (< only before, > only after); info-* files are
    shown but not counted. Returns the printed lines and the exit code (0 when all counted are the same)."""
    root = SNAPSHOTS if root is None else root
    before_dir = resolve_snapshot(before, root)
    after_dir = resolve_snapshot(after, root)
    names = sorted(
        {p.name for d in (before_dir, after_dir) for p in d.glob("*.txt") if p.name.lower() != "taken.txt"},
        key=str.lower,
    )
    out: list[str] = []
    counted = same = 0
    for name in names:
        info = name.lower().startswith("info-")
        mark = " (informational)" if info else ""
        a, b = before_dir / name, after_dir / name
        if not info:
            counted += 1
        if not a.exists() or not b.exists():
            out.append(f"{name:<32} MISSING in {'after' if a.exists() else 'before'}")
            continue
        diff = multiset_diff(read_snapshot_lines(a), read_snapshot_lines(b))
        if not diff:
            if not info:
                same += 1
            out.append(f"{name:<32} SAME{mark}")
            continue
        out.append(f"{name:<32} DIFFERENT, {len(diff)} lines{mark}")
        for side, text in diff[:max_lines]:
            if len(text) > 160:
                text = text[:160] + "..."
            out.append(f"    {side} {text}")
        if len(diff) > max_lines:
            out.append(f"    ... {len(diff) - max_lines} more")
    out.append("")
    out.append(f"{same} of {counted} comparisons the same ({before} -> {after})")
    return out, (0 if same == counted else 1)


def cmd_compare(args: argparse.Namespace) -> int:
    lines, code = compare_snapshots(args.before, args.after, args.max_lines)
    for line in lines:
        say(line)
    return code


# --------------------------------------------------------------------------------------------
# service-install and service-uninstall

SERVICE_PACKAGE_PARTS = (
    "rmstsc-server.exe", "ironrdp_wtsprotocol_provider.dll", r"driver\IronRdpIdd.inf",
    r"driver\IronRdpIdd.dll", r"driver\IronRdpIdd.cat", r"driver\rmstsc-driver.cer",
)

SERVICE_PRECHECK = r"""if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { throw 'the service rmstsc-server is installed already' }
if (Test-Path -LiteralPath 'C:\Program Files\rmstsc-server') { throw 'C:\Program Files\rmstsc-server exists already: remove it or uninstall first' }"""

SERVICE_DISCONNECT = r"""Get-Process -Name rmstsc-server -ErrorAction SilentlyContinue | Stop-Process -Force
$line = (query session | Out-String) -split "`n" | Where-Object { $_ -match <<CONSOLE>> } | Select-Object -First 1
if ($line -and $line -match <<CONSOLE>>) {
    $id = $Matches[1]
    tsdiscon $id
    "console-session $id"
} else { 'console-session none' }"""

SERVICE_INSTALL = r"""Copy-Item -LiteralPath C:\rmstsc\handcheck\package -Destination 'C:\Program Files\rmstsc-server' -Recurse
Remove-Item -LiteralPath C:\rmstsc\handcheck\package -Recurse -Force
$exe = 'C:\Program Files\rmstsc-server\rmstsc-server.exe'
& $exe install --firewall --trust-driver-certificate --restart-termservice --own-transport
if ($LASTEXITCODE -ne 0) { throw "install failed (exit $LASTEXITCODE)" }
Start-Service -Name rmstsc-server
Start-Sleep -Seconds 4
'service: ' + (Get-Service -Name rmstsc-server).Status
'TCP 3391 listening: ' + [bool](Get-NetTCPConnection -LocalPort 3391 -State Listen -ErrorAction SilentlyContinue)
'UDP 4391 open: ' + [bool](Get-NetUDPEndpoint -LocalPort 4391 -ErrorAction SilentlyContinue)
Get-NetFirewallRule | Where-Object { $_.Name -like 'rmstsc-server-*' -or $_.DisplayName -like 'rmstsc-server-*' } | ForEach-Object { 'rule ' + $_.DisplayName + ' ' + $_.Enabled }
Get-Content -LiteralPath C:\ProgramData\rmstsc-server\service.log -ErrorAction SilentlyContinue | Select-Object -Last 15"""

SERVICE_UNINSTALL = r"""$exe = 'C:\Program Files\rmstsc-server\rmstsc-server.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "$exe is missing: nothing to uninstall with" }
if (Get-Service -Name rmstsc-server -ErrorAction SilentlyContinue) { Stop-Service -Name rmstsc-server -Force }
& $exe uninstall --firewall --remove-data --restart-termservice
$code = $LASTEXITCODE
Start-Sleep -Seconds 2
Remove-Item -LiteralPath 'C:\Program Files\rmstsc-server' -Recurse -Force -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath 'C:\Program Files\rmstsc-server') { 'warning: C:\Program Files\rmstsc-server could not be removed' }
if ($code -ne 0) { throw "uninstall exit code $code (see its lines above); run it again after fixing what it names" }
'uninstalled'"""

SERVICE_TSCON = r"""$action = New-ScheduledTaskAction -Execute 'tscon.exe' -Argument '<<ID>> /dest:console'
$principal = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest
Register-ScheduledTask -TaskName 'rmstsc-handcheck-tscon' -Action $action -Principal $principal -Force | Out-Null
Start-ScheduledTask -TaskName 'rmstsc-handcheck-tscon'
Start-Sleep -Seconds 3
Unregister-ScheduledTask -TaskName 'rmstsc-handcheck-tscon' -Confirm:$false
query session | Out-String"""

STANDALONE_START = r"""Start-ScheduledTask -TaskName rmstsc-server-test
Start-Sleep -Seconds 4
Get-Content -LiteralPath C:\rmstsc\server-test.log -ErrorAction SilentlyContinue | Select-Object -First 12"""


def read_kept(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8-sig").strip()
    except FileNotFoundError:
        return None


def cmd_service_install(args: argparse.Namespace) -> int:
    settings = load_settings()
    package = Path(args.package) if args.package else REPO_ROOT / "target" / "windows-sessions"
    for part in SERVICE_PACKAGE_PARTS:
        if not (package / part).exists():
            raise LabError(f"the package lacks {part} ({package}): run just windows-sessions-package")
    remote(settings, SERVICE_PRECHECK)

    snapshot = f"before-service-{dt.datetime.now():%Y%m%d-%H%M%S}"
    take_snapshot(settings, snapshot)
    write_lines(SNAPSHOTS / "last-before-service.txt", [snapshot])

    # The standalone server off, the test account's console session disconnected (its id kept).
    lines = remote(settings, fill(SERVICE_DISCONNECT, CONSOLE=ps_literal(console_pattern(settings.test_user, r"\s+(\d+)"))))
    found = [m.group(1) for m in (re.match(r"^console-session (\S+)", line) for line in lines) if m]
    if not found:
        raise LabError("the test host did not say which console session it disconnected")
    write_lines(SNAPSHOTS / "console-session.txt", [found[0]])
    say(f"{settings.test_user}'s console session: {found[0]} (disconnected)")

    remote(settings, r"Remove-Item -LiteralPath C:\rmstsc\handcheck\package -Recurse -Force -ErrorAction SilentlyContinue; New-Item -ItemType Directory -Force -Path C:\rmstsc\handcheck | Out-Null")
    copy_to_host(settings, package, "C:/rmstsc/handcheck/package", recurse=True)
    remote_print(settings, SERVICE_INSTALL)
    return 0


def cmd_service_uninstall(args: argparse.Namespace) -> int:
    settings = load_settings()
    remote_print(settings, SERVICE_UNINSTALL)

    console_id = read_kept(SNAPSHOTS / "console-session.txt") or "none"
    if re.fullmatch(r"\d+", console_id):
        remote_print(settings, fill(SERVICE_TSCON, ID=console_id))
    else:
        user = settings.test_user
        say(f"no console session of {user} was kept; put {user} at the console by hand (see the checklist)")

    if not args.no_standalone:
        remote_print(settings, STANDALONE_START)

    before = read_kept(SNAPSHOTS / "last-before-service.txt")
    if before is None:
        raise LabError("no snapshot name from service-install; compare by hand with python tools/lab.py compare")
    after = f"after-service-{dt.datetime.now():%Y%m%d-%H%M%S}"
    take_snapshot(settings, after)
    lines, code = compare_snapshots(before, after)
    for line in lines:
        say(line)
    return code


# --------------------------------------------------------------------------------------------
# motion

MOTION_TASK = "rmstsc-handcheck-motion"

MOTION_STOP_IT = r"""Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" | Where-Object { $_.CommandLine -like '*rmstsc\handcheck\motion.ps1*' } | ForEach-Object { Invoke-CimMethod -InputObject $_ -MethodName Terminate | Out-Null; 'ended the writer, process ' + $_.ProcessId }
Unregister-ScheduledTask -TaskName '<<TASK>>' -Confirm:$false -ErrorAction SilentlyContinue"""

MOTION_STOP = r"""<<STOP_IT>>
Remove-Item -LiteralPath C:\rmstsc\handcheck\motion.ps1 -ErrorAction SilentlyContinue
'motion stopped'"""

# The writers, as they run on the test host (ASCII only).
MOTION_WRITERS = {
    "full": r"""$Host.UI.RawUI.WindowTitle = 'rmstsc motion (full)'
$chars = [char[]](33..126)
$random = New-Object System.Random 7
$text = -join (1..20000 | ForEach-Object { $chars[$random.Next($chars.Length)] })
$k = 0
while ($true) {
    $w = [Math]::Max(20, [Console]::WindowWidth - 1)
    $k = ($k + 131) % (20000 - $w)
    [Console]::Out.WriteLine($text.Substring($k, $w))
}""",
    "scroll": r"""$Host.UI.RawUI.WindowTitle = 'rmstsc motion (scroll)'
$i = 0
while ($true) {
    $i++
    [Console]::Out.WriteLine(('{0,8}  The quick brown fox jumps over the lazy dog. 0123456789' -f $i))
    Start-Sleep -Milliseconds 30
}""",
}

MOTION_START = r"""<<STOP_IT>>
New-Item -ItemType Directory -Force -Path C:\rmstsc\handcheck | Out-Null
[System.IO.File]::WriteAllBytes('C:\rmstsc\handcheck\motion.ps1', [Convert]::FromBase64String('<<WRITER>>'))
$action = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument <<ARGUMENT>>
$principal = New-ScheduledTaskPrincipal -UserId <<USER>> -LogonType Interactive
Register-ScheduledTask -TaskName '<<TASK>>' -Action $action -Principal $principal -Force | Out-Null
Start-ScheduledTask -TaskName '<<TASK>>'
Start-Sleep -Seconds 3
$running = @(Get-CimInstance Win32_Process -Filter "Name = 'powershell.exe'" | Where-Object { $_.CommandLine -like '*rmstsc\handcheck\motion.ps1*' })
if ($running.Count -gt 0) { 'motion (<<KIND>>) running in session ' + $running[0].SessionId } else { <<WARNING>> }"""


def motion_script(settings: Settings, kind: str) -> str:
    stop_it = fill(MOTION_STOP_IT, TASK=MOTION_TASK)
    if kind == "stop":
        return fill(MOTION_STOP, STOP_IT=stop_it)
    maximise = "/max " if kind == "full" else ""
    argument = ps_literal('/c start "rmstsc motion" ' + maximise + " powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\\rmstsc\\handcheck\\motion.ps1")
    # Written with CRLF, the bytes the old script put there.
    writer = base64.b64encode(MOTION_WRITERS[kind].replace("\n", "\r\n").encode("ascii")).decode("ascii")
    return fill(
        MOTION_START, STOP_IT=stop_it, WRITER=writer, ARGUMENT=argument, USER=ps_literal(settings.test_user),
        TASK=MOTION_TASK, KIND=kind.capitalize(),
        WARNING=ps_literal(f"warning: the writer did not start (is {settings.test_user} logged on?)"),
    )


def cmd_motion(args: argparse.Namespace) -> int:
    settings = load_settings()
    remote_print(settings, motion_script(settings, args.kind))
    return 0


# --------------------------------------------------------------------------------------------
# window


def window_extras(args: argparse.Namespace) -> list[str]:
    extra = list(args.extra or [])
    if extra and extra[0] == "--":
        extra = extra[1:]
    return extra


def window_summary(title: str, code: str, lines: Sequence[LogLine]) -> list[str]:
    rows: dict[str, str] = {}
    for line in lines:
        if not has("info panel", line.text):
            continue
        m = re.search(r'section=("[^"]*"|\S+)\s+row=("[^"]*"|\S+)\s+value=(.*?)\s*$', line.text, re.IGNORECASE)
        if m:
            rows[f"{m.group(1).strip(chr(34))} / {m.group(2).strip(chr(34))}"] = m.group(3)
    summary = [f"Window, {title} server, exit code {code}; {len(lines)} log lines", "  info panel, last values:"]
    summary += [f"    {key:<40} {value}" for key, value in rows.items()]
    # The window's own summary ("Window frames"): redraws in each window of about a second.
    presented = []
    for line in lines:
        if has("Window frames", line.text) and has(r"window_ms=(\d+)", line.text):
            ms = float(re.search(r"window_ms=(\d+)", line.text, re.IGNORECASE).group(1))
            redraws_match = re.search(r"\bredraws=(\d+)", line.text, re.IGNORECASE)
            redraws = float(redraws_match.group(1)) if redraws_match else 0.0
            if ms > 0:
                presented.append(redraws * 1000 / ms)
    if presented:
        summary.append(f"  window redraws per second: median {fmt_n(median(presented), 0)}, lowest {fmt_n(min(presented), 0)}, {len(presented)} seconds")
    else:
        summary.append("  window redraws per second: no summary found in the log (see window.log, rmstsc_frames lines)")
    if not lines:
        summary.append("  the log is empty: start rmstsc-gui from a terminal instead to see its output")
    return summary


def cmd_window(args: argparse.Namespace) -> int:
    settings = load_settings()
    m = mode_config(args.mode, settings)
    extra = window_extras(args)
    run = new_run_folder(f"window-{args.mode}")
    log = run / "window.log"
    fingerprint = server_fingerprint(settings, args.mode)
    arguments = [settings.address, "--port", str(m.tcp_port), "--user", settings.test_user, "--cert-sha256", fingerprint, "--log-info-panel", "--log-graphics"]
    if "--no-own-transport" not in extra:
        arguments.append("--own-transport")
    arguments += extra
    window = None
    try:
        window = start_with_password(laptop_exe("rmstsc-gui"), arguments, log, run / "window.out", settings.password_file, window=True)
        say(f"the window is open (process {window.pid}); close it when done. Log: {log}")
        window.wait()
    finally:
        stop_process(window, "the window was stopped")
    lines = read_client_log(log)
    summary = window_summary(m.title, exit_code(window), lines)
    write_lines(run / "summary.txt", summary)
    for line in summary:
        say(line)
    say(f"files: {run}")
    return 0


# --------------------------------------------------------------------------------------------
# headless

ADDRESS_WATCH = r"""while ($true) {
    $a = @(Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } |
        ForEach-Object { "$($_.InterfaceAlias)=$($_.IPAddress)" } | Sort-Object) -join ', '
    [Console]::Out.WriteLine('addresses:' + $a)
    [Console]::Out.Flush()
    Start-Sleep -Milliseconds 250
}"""


class AddressWatch:
    """The laptop's own IPv4 addresses four times a second, from one local Windows PowerShell
    (Get-NetIPAddress, as before). Changes arrive on a queue with the laptop's UTC time."""

    def __init__(self) -> None:
        encoded = base64.b64encode(ADDRESS_WATCH.encode("utf-16-le")).decode("ascii")
        self.process = subprocess.Popen(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        )
        self.changes: "queue.Queue[tuple[dt.datetime, str]]" = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        last = None
        for raw in self.process.stdout:
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            if not line.startswith("addresses:"):
                continue
            now = line[len("addresses:"):]
            if now != last:
                self.changes.put((utc_now(), now))
                last = now

    def drain(self) -> list[tuple[dt.datetime, str]]:
        found = []
        while True:
            try:
                found.append(self.changes.get_nowait())
            except queue.Empty:
                return found

    def stop(self) -> None:
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()


EVENT_PATTERN = "connect|paused|resumed|stopped|transport"


def metrics_line(metrics: dict, names: Sequence[str], lists: Sequence[str] = ()) -> str:
    parts = []
    for name in names:
        parts.append(f"{name}=[{metric(metrics, name)}]" if name in lists else f"{name}={metric(metrics, name)}")
    return " ".join(parts)


def headless_summary(title: str, seconds: int, code: str, lines: Sequence[LogLine], changes: Sequence[tuple[dt.datetime, str]], metrics: dict | None) -> list[str]:
    summary = [f"Headless, {title} server, {seconds} s; client exit code {code}", "  timeline (UTC):"]
    events = [(line.time, line.text) for line in lines if has(EVENT_PATTERN, line.text)]
    events += [(when, f"laptop addresses: {addresses or 'none'}") for when, addresses in changes]
    summary += [f"    {fmt_time(when, 3)} {text}" for when, text in sorted(events, key=lambda e: e[0])]
    # Each resume after the laptop got an address back.
    for when, addresses in changes[1:]:
        if not addresses:
            continue
        resumed = find_after(lines, when, r"\bresumed$|\bconnected$")
        picture = find_after(lines, when, "rmstsc_frames")
        summary.append(
            f"  after addresses changed at {fmt_time(when, 1)}: resumed or connected after {format_seconds(when, resumed)}, "
            f"picture after {format_seconds(when, picture)} (target: 2 s)"
        )
    if metrics is not None:
        summary.append("  metrics: " + metrics_line(
            metrics,
            ["connects", "reconnect_attempts", "outages_ms", "pauses_ms", "transports", "stop_reason", "server_end_reason"],
            ["outages_ms", "pauses_ms", "transports"],
        ))
    else:
        summary.append("  no metrics.json")
    return summary


def cmd_headless(args: argparse.Namespace) -> int:
    settings = load_settings()
    m = mode_config(args.mode, settings)
    run = new_run_folder(f"headless-{args.mode}")
    log = run / "client.log"
    metrics_path = run / "metrics.json"
    fingerprint = server_fingerprint(settings, args.mode)

    client = None
    watch = None
    changes: list[tuple[dt.datetime, str]] = []
    try:
        arguments = client_arguments(settings, args.mode, fingerprint, metrics_path, args.seconds)
        client = start_with_password(laptop_exe("rmstsc"), arguments, log, run / "client.out", settings.password_file)
        say(f"client running for {args.seconds} s; do the step now")
        watch = AddressWatch()
        while client.poll() is None:
            for when, addresses in watch.drain():
                changes.append((when, addresses))
                say(f"{fmt_time(when, 1)} addresses: {addresses or 'none'}")
            time.sleep(0.25)
        for when, addresses in watch.drain():
            changes.append((when, addresses))
    finally:
        if watch is not None:
            watch.stop()
        stop_process(client, "the client was stopped (no metrics written)")

    summary = headless_summary(m.title, args.seconds, exit_code(client), read_client_log(log), changes, read_metrics(metrics_path))
    write_lines(run / "summary.txt", summary)
    for line in summary:
        say(line)
    say(f"files: {run}")
    return 0


# --------------------------------------------------------------------------------------------
# cut


def cut_summary(
    m: Mode, seconds: int, code: str, lines: Sequence[LogLine], blocked_at: dt.datetime | None,
    opened_at: dt.datetime | None, metrics: dict | None,
) -> list[str]:
    paused = find_after(lines, blocked_at, "paused:")
    resumed = find_after(lines, opened_at, r"\bresumed$")
    picture = find_after(lines, opened_at, "rmstsc_frames")
    reconnect = find_after(lines, blocked_at, "reconnecting")
    summary = [
        f"Cut of {seconds} s, {m.title} server ({m.tcp_port}/{m.quic_port}), client exit code {code}",
        f"  pause shown after the cut:        {format_seconds(blocked_at, paused)}   (target: within 4 s)",
        f"  packets back after ports opened:  {format_seconds(opened_at, resumed)}",
        f"  picture back after ports opened:  {format_seconds(opened_at, picture)}   (target 26 s: within 1 s; first frame summary, about 1 s resolution)",
        f"  reconnect started after the cut:  {format_seconds(blocked_at, reconnect)}   (target 26 s: none)",
    ]
    if metrics is not None:
        summary += [
            "  metrics: " + metrics_line(metrics, ["connects", "reconnect_attempts", "outages_ms", "pauses_ms"], ["outages_ms", "pauses_ms"]),
            "           " + metrics_line(metrics, ["transports", "transport", "round_trip_ms_min", "lost_packets", "frames"], ["transports"]),
            "           " + metrics_line(metrics, ["stop_reason", "server_end_reason"]),
        ]
    else:
        summary.append("  no metrics.json (the client did not end by itself)")
    summary.append("  client log (events):")
    summary += [f"    {fmt_time(line.time, 3)} {line.text}" for line in lines if has(EVENT_PATTERN, line.text)]
    if seconds <= 60:
        expect = "no reconnect; no logon or reconnection in Windows' log"
    else:
        expect = "Windows told the connection broke about 75 s after the stall began; a new logon joins the same session"
    summary.append(f"  expected: {expect}")
    return summary


def cmd_cut(args: argparse.Namespace) -> int:
    settings = load_settings()
    m = mode_config(args.mode, settings)
    run = new_run_folder(f"cut{args.seconds}-{args.mode}")
    log = run / "client.log"
    metrics_path = run / "metrics.json"
    fingerprint = server_fingerprint(settings, args.mode)
    server_offset = remote_file_length(settings, m.log)
    start = utc_now()
    connect_allowance = 20
    duration = connect_allowance + args.lead + args.seconds + args.tail

    client = None
    blocked_at = opened_at = None
    try:
        arguments = client_arguments(settings, args.mode, fingerprint, metrics_path, duration)
        client = start_with_password(laptop_exe("rmstsc"), arguments, log, run / "client.out", settings.password_file)
        if not wait_connected(client, log, connect_allowance):
            raise LabError(f"the client did not connect within {connect_allowance} s; see {log}")
        say(f"connected; {args.lead} s of picture before the cut")
        time.sleep(args.lead)
        try:
            blocked_at = block_server_ports(settings, [m.tcp_port], [m.tcp_port, m.quic_port], watchdog_seconds=args.seconds + 120)
            say(f"ports {m.tcp_port}/tcp+udp and {m.quic_port}/udp blocked at {fmt_time(blocked_at, 1)} UTC for {args.seconds} s")
            time.sleep(args.seconds)
        finally:
            opened_at = unblock_server_ports(settings)
            say(f"ports open again at {fmt_time(opened_at, 1)} UTC")
        say(f"waiting for the client to finish (about {args.tail} s)")
        try:
            client.wait(duration + 30)
        except subprocess.TimeoutExpired:
            pass
    finally:
        stop_process(client, "the client was stopped (no metrics written)")

    summary = cut_summary(m, args.seconds, exit_code(client), read_client_log(log), blocked_at, opened_at, read_metrics(metrics_path))
    server_lines = read_remote_file_from(settings, m.log, server_offset)
    write_lines(run / "server.log", server_lines)
    if args.mode == "service":
        events = session_events(settings, start)
        write_lines(run / "windows-sessions.txt", events)
        summary.append("  Windows' session log since the start (the test host's local time):")
        summary += [f"    {event}" for event in events]
    summary.append(f"  server log appended: {len(server_lines)} lines in server.log")
    write_lines(run / "summary.txt", summary)
    for line in summary:
        say(line)
    say(f"files: {run}")
    return 0


# --------------------------------------------------------------------------------------------
# connect-times


def cmd_connect_times(args: argparse.Namespace) -> int:
    settings = load_settings()
    m = mode_config(args.mode, settings)
    run = new_run_folder(f"connect-{args.mode}")
    fingerprint = server_fingerprint(settings, args.mode)
    exe = laptop_exe("rmstsc")
    results: list[tuple[str, float, str]] = []

    def measure(series: str, index: int, no_own_transport: bool = False) -> None:
        metrics_path = run / f"{series}-{index}.json"
        log = run / f"{series}-{index}.log"
        arguments = client_arguments(settings, args.mode, fingerprint, metrics_path, 4, no_own_transport=no_own_transport)
        client = start_with_password(exe, arguments, log, run / f"{series}-{index}.out", settings.password_file)
        try:
            try:
                client.wait(40)
            except subprocess.TimeoutExpired:
                raise LabError(f"client run {series}-{index} did not end; see {log}") from None
        finally:
            stop_process(client)
        metrics = read_metrics(metrics_path)
        if metrics is None:
            raise LabError(f"no metrics from {series}-{index} (exit {client.returncode}); see {log}")
        transports = metrics.get("transports")
        transport = "+".join(ps_str(t) for t in transports) if transports else metric(metrics, "transport")
        say(f"  {series:<8} {index:>2}: {metric(metrics, 'first_connect_ms'):>6} ms  {transport}")
        results.append((series, float(metrics.get("first_connect_ms") or 0), transport))
        time.sleep(2)

    for i in range(1, args.count + 1):
        measure("tcp", i, no_own_transport=True)
    for i in range(1, args.count + 1):
        measure("quic", i)
    try:
        block_server_ports(settings, udp=[m.quic_port], watchdog_seconds=60 * args.count + 120)
        say(f"UDP {m.quic_port} blocked")
        for i in range(1, args.count + 1):
            measure("blocked", i)
    finally:
        unblock_server_ports(settings)
        say(f"UDP {m.quic_port} open again")

    summary = [f"Time to connect, {m.title} server, {args.count} each (first_connect_ms)"]
    medians = {}
    for series in ("tcp", "quic", "blocked"):
        ms = [r[1] for r in results if r[0] == series]
        transports = ", ".join(sorted({r[2] for r in results if r[0] == series}, key=str.lower))
        medians[series] = median(ms)
        summary.append(
            f"  {series:<8} median {fmt_n(medians[series], 0):>7} ms  min {fmt_n(min(ms) if ms else '', 0):>6}  "
            f"max {fmt_n(max(ms) if ms else '', 0):>6}  transports: {transports}"
        )
    summary.append(f"  quic - tcp    = {fmt_n(medians['quic'] - medians['tcp'], 0)} ms (target: 10 ms or less)")
    summary.append(f"  blocked - tcp = {fmt_n(medians['blocked'] - medians['tcp'], 0)} ms (target: about 400, the wait)")
    write_lines(run / "summary.txt", summary)
    for line in summary:
        say(line)
    say(f"files: {run}")
    return 0


# --------------------------------------------------------------------------------------------
# limited-link


def file_lines(path: Path) -> list[str]:
    try:
        return path.read_text(encoding="utf-8", errors="replace").splitlines()
    except FileNotFoundError:
        return []


def first_matching(lines: Sequence[str], pattern: str) -> str | None:
    return next((line for line in lines if has(pattern, line)), None)


def limited_summary(
    title: str, rate_mbit: float, delay_ms: int, queue_ms: int, code: str, lines: Sequence[LogLine],
    relay_lines: Sequence[str], metrics: dict | None,
) -> list[str]:
    # Frames per second from the once-a-second summaries, skipping the first 5 s after connecting.
    connected = next((line for line in lines if has(r"\bconnected$", line.text)), None)
    rates = []
    for line in lines:
        if not has("rmstsc_frames", line.text):
            continue
        if connected and line.time < connected.time + dt.timedelta(seconds=5):
            continue
        window = re.search(r"window_ms=(\d+)", line.text, re.IGNORECASE)
        frames = re.search(r"graphics_frames=(\d+)", line.text, re.IGNORECASE)
        if window and frames and float(window.group(1)) > 0:
            rates.append(float(frames.group(1)) * 1000 / float(window.group(1)))
    # The picture's rate through the relay, from its counters (bytes to the client, one per second).
    down = [float(m.group(1)) for m in (re.search(r"down_bytes=(\d+)", line, re.IGNORECASE) for line in relay_lines) if m]
    kbits = [r for r in ((down[i] - down[i - 1]) * 8 / 1000 for i in range(1, len(down))) if r > 0]
    last_counters = next((line for line in reversed(relay_lines) if has("^counters ", line)), "")
    rate = f"{ps_str(rate_mbit)} Mbit/s" if rate_mbit > 0 else "no limit"
    limit = f"{ps_str(rate_mbit * 1000)} kbit/s; within a fifth over it is the target" if rate_mbit > 0 else "none"
    summary = [
        f"Limited link, {title} server: {rate}, {delay_ms} ms each way, queue {queue_ms} ms; client exit code {code}",
        f"  frames per second (after the first 5 s): median {fmt_n(median(rates), 1)}, lowest {fmt_n(min(rates) if rates else '', 1)}, {len(rates)} seconds",
        f"  picture through the relay: median {fmt_n(median(kbits), 0)} kbit/s, highest {fmt_n(max(kbits) if kbits else '', 0)} kbit/s (limit {limit})",
        f"  relay at the end: {last_counters}",
    ]
    if metrics is not None:
        summary.append("  metrics: " + metrics_line(
            metrics,
            ["transport", "round_trip_ms_min", "round_trip_ms_last", "lost_packets", "bytes_in", "frames", "reconnect_attempts", "pauses_ms"],
            ["pauses_ms"],
        ))
    else:
        summary.append("  no metrics.json")
    return summary


def cmd_limited_link(args: argparse.Namespace) -> int:
    settings = load_settings()
    m = mode_config(args.mode, settings)
    run = new_run_folder(f"limited-{ps_str(args.rate_mbit)}mbit-{args.mode}")
    fingerprint = server_fingerprint(settings, args.mode)
    relay_out = run / "relay.out"
    log = run / "client.log"
    metrics_path = run / "metrics.json"

    relay_args = [
        "--upstream", settings.address, "--tcp-port", str(m.tcp_port), "--quic-port", str(m.quic_port),
        "--delay-ms", str(args.delay_ms), "--queue-ms", str(args.queue_ms), "--seconds", str(args.seconds + 60),
    ]
    if args.rate_mbit > 0:
        relay_args += ["--rate-mbit", ps_str(args.rate_mbit)]
    relay = client = None
    try:
        with open(relay_out, "wb") as out, open(run / "relay.err", "wb") as err:
            relay = subprocess.Popen([str(laptop_exe("rmstsc-chaos-relay")), *relay_args], stdin=subprocess.DEVNULL, stdout=out, stderr=err)
        until = time.monotonic() + 10
        while first_matching(file_lines(relay_out), "^udp ") is None and time.monotonic() < until:
            time.sleep(0.2)
        relay_lines = file_lines(relay_out)
        if first_matching(relay_lines, "^udp ") is None:
            raise LabError(f"the relay did not start; see {run / 'relay.err'}")
        tcp_port = int(first_matching(relay_lines, "^tcp ").split(":")[-1])
        udp_port = int(first_matching(relay_lines, "^udp ").split(":")[-1])
        limit = f"{ps_str(args.rate_mbit)} Mbit/s" if args.rate_mbit > 0 else "no rate limit"
        say(f"relay: tcp 127.0.0.1:{tcp_port}, udp 127.0.0.1:{udp_port}; {limit}, {args.delay_ms} ms each way, queue {args.queue_ms} ms")

        arguments = client_arguments(settings, args.mode, fingerprint, metrics_path, args.seconds, target_host="127.0.0.1", port=tcp_port, quic_port=udp_port)
        client = start_with_password(laptop_exe("rmstsc"), arguments, log, run / "client.out", settings.password_file)
        say(f"client running for {args.seconds} s")
        try:
            client.wait(args.seconds + 40)
        except subprocess.TimeoutExpired:
            pass
    finally:
        stop_process(client, "the client was stopped (no metrics written)")
        stop_process(relay)

    summary = limited_summary(
        m.title, args.rate_mbit, args.delay_ms, args.queue_ms, exit_code(client), read_client_log(log),
        file_lines(relay_out), read_metrics(metrics_path),
    )
    write_lines(run / "summary.txt", summary)
    for line in summary:
        say(line)
    say(f"files: {run}")
    return 0


# --------------------------------------------------------------------------------------------
# unblock


def cmd_unblock(args: argparse.Namespace) -> int:
    settings = load_settings()
    unblock_server_ports(settings)
    remote_print(settings, fill(r"""$left = @(Get-NetFirewallRule -Group '<<GROUP>>' -ErrorAction SilentlyContinue)
if ($left.Count -eq 0) { 'no block rules left' } else { 'still there: ' + (($left | ForEach-Object Name) -join ', ') }""", GROUP=CUT_GROUP))
    return 0


# --------------------------------------------------------------------------------------------
# The command line


def int_range(low: int, high: int) -> Callable[[str], int]:
    def parse(text: str) -> int:
        try:
            value = int(text)
        except ValueError:
            raise argparse.ArgumentTypeError(f"not a whole number: {text}") from None
        if not low <= value <= high:
            raise argparse.ArgumentTypeError(f"{value} is outside {low} to {high}")
        return value
    return parse


def snapshot_name(text: str) -> str:
    if not SNAPSHOT_NAME.match(text):
        raise argparse.ArgumentTypeError("letters, digits, '.', '_' and '-' only")
    return text


def add_mode(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--mode", type=str.lower, choices=["standalone", "service"], default="standalone",
        help="standalone: plan 5's server, TCP 3390 and QUIC 4390 (default); service: the service's Windows sessions, 3391 and 4391",
    )


# Each subcommand's one-line summary and its description (what the old script's header said).
HELP = {
    "deploy": (
        "build plan 5's standalone server and deploy it with the own transport",
        r"""Builds plan 5's standalone server for x64 and deploys it on the test host with the own
transport on (QUIC on UDP 4390), then starts it in the test account's console session.

Changes on the test host:
  - C:\rmstsc\rmstsc-server.exe replaced; C:\rmstsc\start-server.cmd rewritten with
    `--own-transport --quic-port 4390`. The first run keeps both as they were in
    C:\rmstsc\before-plan7\ (never overwritten afterwards);
  - the firewall rule rmstsc-server-test-QUIC-In (inbound UDP 4390, allow), if missing;
  - the server process stopped and started again (scheduled task rmstsc-server-test).
Undo: deploy --restore (puts both files back from before-plan7, removes the rule, starts the
server again).

Needs the test account logged on at the test host's console (see docs/hand-checks/plan7.md);
the server cannot capture otherwise. Refuses while the service rmstsc-server is installed: both
have the same process name.""",
    ),
    "service-install": (
        "install the service (Windows sessions) with the own transport, after a snapshot",
        r"""Installs the service (Windows sessions) on the test host with the own transport, after a
snapshot.

Steps: snapshot before-service-<time> (the name is kept in
target\lab-snapshots\last-before-service.txt for service-uninstall); stops plan 5's standalone
server; disconnects the test account's console session (tsdiscon, so a logon does not meet
Windows' "sign in anyway" prompt; its id is kept in target\lab-snapshots\console-session.txt);
copies the package to C:\Program Files\rmstsc-server; runs
  rmstsc-server install --firewall --trust-driver-certificate --restart-termservice --own-transport
(`--own-transport` is what puts QUIC on 4391 and the rule rmstsc-server-QUIC-In; without it the
service is TCP only); starts the service; shows its ports and log.

Changes on the test host: everything `install` lists (docs/reference.md, "The service"): the
service, its three firewall rules, the provider's class, the listener RMSTSC-Tcp, the driver
package, the certificate in Root and TrustedPublisher, C:\ProgramData\IronRDPDisplay and
C:\ProgramData\rmstsc-server; TermService restarted (ends every Remote Desktop session there);
the folder C:\Program Files\rmstsc-server; the standalone server stopped; the test account's
console session disconnected. Undo: service-uninstall (uninstalls, compares with the snapshot,
puts the session back at the console, starts the standalone server again).

The package comes from `just windows-sessions-package` (target\windows-sessions).""",
    ),
    "service-uninstall": (
        "uninstall the service and check the test host against the snapshot",
        r"""Uninstalls the service from the test host and checks the machine against the snapshot taken
by service-install.

Steps: stops the service; runs
  rmstsc-server uninstall --firewall --remove-data --restart-termservice
removes C:\Program Files\rmstsc-server; moves the test account's console session (the id
service-install kept) back to the console with tscon, through a one-shot SYSTEM task
(rmstsc-handcheck-tscon, deleted right after); starts plan 5's standalone server again (unless
--no-standalone); takes snapshot after-service-<time> and compares it with the one before.
Exit code: the comparison's (0 when every counted comparison is the same).

Changes on the test host: removes everything the install added (the uninstall's own list), the
program's folder, TermService restarted (ends every Remote Desktop session there); the session
moved to the console; the standalone server started. Undo: service-install.""",
    ),
    "snapshot": (
        "take a snapshot of what the service's install touches (reads only)",
        r"""Takes a snapshot of what the service's install touches on the test host, into
target\lab-snapshots\<name>\ on the laptop, one text file per comparison.

Changes on the test host: nothing (reads only; writes no file there). Undo: delete the folder on
the laptop.

The eleven comparisons of plan 6 (docs/verification.md, "Plan 6: install, uninstall and
recover"): the WinStations and TermService registry keys, the provider's COM class, the driver
store's list, services, firewall rules, the Root and TrustedPublisher stores' thumbprints, the
two directories (C:\ProgramData\IronRDPDisplay, C:\ProgramData\rmstsc-server), the Ctrl+Alt+Del
policy. Added for plan 7: our firewall rules with their ports (the QUIC rules among them), and
the program's folder C:\Program Files\rmstsc-server. Informational only (compare shows them but
does not count them): sessions and our scheduled tasks.""",
    ),
    "compare": (
        "compare two snapshots; exit code 0 when every counted comparison is the same",
        r"""Compares two snapshots made by snapshot and prints, per comparison, SAME or the lines that
differ (< only before, > only after). Files named info-* are shown but not counted.
Exit code 0 when every counted comparison is the same, 1 otherwise.

--before and --after take a snapshot's name (under target\lab-snapshots) or a folder's path.

Changes on the test host: nothing (reads files on the laptop only).""",
    ),
    "motion": (
        "start (full, scroll) or stop moving text on the test host's screen",
        r"""Starts or stops moving text on the test host's screen, in the test account's session, so
there is a picture to measure: scroll = a console window of ordinary size with a line every
30 ms (plan 5's "text scrolling in a console window"); full = a maximised console flooded with
random text (plan 5's "a full screen of moving text", about 64 KB a frame); stop = ends it.

Changes on the test host:
  - C:\rmstsc\handcheck\motion.ps1 (the text writer) and the scheduled task
    rmstsc-handcheck-motion (runs it as the test account, only while it is logged on);
  - a console window in the test account's session.
Undo: motion stop (ends only the writer this tool started, by its command line; removes the
task and the file). No key is sent anywhere.

With the service, the test account may have more than one session; Windows starts the task in
the session it picks. If the client's picture stays still, start motion by hand there.""",
    ),
    "window": (
        "open the window client inside QUIC and summarise its info panel",
        r"""Opens the window client against the test host inside QUIC, logged on as the test account,
with the info panel's rows logged every 5 s (--log-info-panel) and the frame path once a second
(--log-graphics). For the parts a person must watch: 60 frames per second by eye, the
clipboard, sound, typing, the lock screen. When the window is closed it prints the last value
of each info panel row and the frames presented per second.

More arguments for rmstsc-gui go after `--`, so they may start with dashes:
  python tools/lab.py window -- --no-own-transport
(--no-own-transport among them also leaves out --own-transport.)

Changes on the test host: a logon of the test account (the server's session; in the service a
Windows session). Nothing else. On the laptop: the run's folder under target\lab-runs.""",
    ),
    "headless": (
        "run the headless client inside QUIC while you change the laptop's network",
        r"""The headless client against the test host inside QUIC for --seconds, for what a person does
meanwhile (Wi-Fi off and on, Wi-Fi to a cable, a second client). It watches the laptop's own
IPv4 addresses four times a second, so the summary can say how long after the laptop had an
address again the session resumed (target: picture within 2 s, no reconnect).

Needs SSH only at the start (the certificate's fingerprint); Wi-Fi may go off afterwards.

Changes on the test host: a logon of the test account (the server's session). Nothing else.""",
    ),
    "cut": (
        "cut the server's ports for --seconds while the headless client runs inside QUIC",
        r"""A link cut of --seconds against the test host while the headless client runs inside QUIC,
and the figures of plan 7's targets table: when the pause showed, when packets and the picture
came back after the ports opened, reconnects and outages, and (service) Windows' session log.

Changes on the test host, for the cut only: block rules rmstsc-handcheck-cut-{In,Out}-{TCP,UDP}
on the server's ports (TCP and UDP of the RDP port, UDP of the QUIC port) and the one-shot
SYSTEM task rmstsc-handcheck-unblock that removes them if this tool never gets to. Both are
removed at the end, also on an error or Ctrl+C. Undo by hand: unblock

Files on the laptop: target\lab-runs\<time>-cut<N>-<mode>\ (client log, metrics.json, the server
log appended during the run, summary.txt).

  python tools/lab.py cut --seconds 26                   # plan 5's server (standalone)
  python tools/lab.py cut --seconds 26 --mode service    # the service, Windows session
  python tools/lab.py cut --seconds 96 --mode service""",
    ),
    "connect-times": (
        "time --count connects each over TCP, inside QUIC and with the QUIC port blocked",
        r"""Time to connect, plan 7's targets table: --count connects each over TCP alone, inside QUIC,
and with the QUIC port blocked (the client waits 400 ms, then TCP). Prints the medians and the
targets: QUIC no more than TCP plus 10 ms; blocked about TCP plus 400 ms.

Each connect is a logon of the test account (one per run of the client; the server's throttle
does not slow successful logons). The figure is the client's first_connect_ms (start to
connected).

Changes on the test host, for the blocked series only: block rules
rmstsc-handcheck-cut-{In,Out}-UDP on the QUIC port and the task rmstsc-handcheck-unblock;
removed at the end, also on an error or Ctrl+C. Undo by hand: unblock""",
    ),
    "limited-link": (
        "run the headless client through the chaos relay with the link limited",
        r"""The headless client inside QUIC through the chaos relay on the laptop, with the link limited
(plan 7, "the encoder follows the connection"): by default 5 Mbit/s, 10 ms each way, a 50 ms
queue. Start moving text first (motion full). Prints frames per second, the picture's rate
through the relay, datagrams the queue dropped, round trip and loss.

Changes on the test host: nothing. On the laptop: the relay listens on two loopback ports for
the run and ends with it.

  python tools/lab.py limited-link --rate-mbit 0      # the same path without a limit, to compare""",
    ),
    "unblock": (
        "remove block rules and the watchdog task an interrupted cut left behind",
        r"""Removes what cut and connect-times put on the test host for a cut, if a run was interrupted
before it could: the block rules of group rmstsc-handcheck-cut and the task
rmstsc-handcheck-unblock. Safe to run any time.

Changes on the test host: removes only those rules and that task. Undo: nothing to undo.""",
    ),
}


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python tools/lab.py", description=__doc__.split("\n\n", 1)[0],
        epilog=f"Settings: lab.toml at the repository root (copy {EXAMPLE}). "
        "Run folders: target/lab-runs; snapshots: target/lab-snapshots.",
    )
    sub = parser.add_subparsers(dest="command", required=True, metavar="<subcommand>")

    def add(name: str, function: Callable[[argparse.Namespace], int]) -> argparse.ArgumentParser:
        summary, description = HELP[name]
        p = sub.add_parser(name, help=summary, description=description, formatter_class=argparse.RawDescriptionHelpFormatter)
        p.set_defaults(func=function)
        return p

    p = add("deploy", cmd_deploy)
    p.add_argument("--skip-build", action="store_true", help="deploy the exe already built")
    p.add_argument("--restore", action="store_true", help="put back the server kept in C:\\rmstsc\\before-plan7")

    p = add("service-install", cmd_service_install)
    p.add_argument("--package", default="", help="the package folder (default target\\windows-sessions)")

    p = add("service-uninstall", cmd_service_uninstall)
    p.add_argument("--no-standalone", action="store_true", help="do not start plan 5's standalone server again")

    p = add("snapshot", cmd_snapshot)
    p.add_argument("--name", required=True, type=snapshot_name, help="the snapshot's name, e.g. before-service")
    p.add_argument("--force", action="store_true", help="overwrite a snapshot of that name")

    p = add("compare", cmd_compare)
    p.add_argument("--before", required=True)
    p.add_argument("--after", required=True)
    p.add_argument("--max-lines", type=int, default=25, help="differing lines shown per comparison (default 25)")

    p = add("motion", cmd_motion)
    p.add_argument("kind", type=str.lower, choices=["full", "scroll", "stop"])

    p = add("window", cmd_window)
    add_mode(p)
    p.add_argument("extra", nargs="*", metavar="-- EXTRA", help="more arguments for rmstsc-gui, after --")

    p = add("headless", cmd_headless)
    p.add_argument("--seconds", type=int_range(10, 3600), default=120, help="10 to 3600 (default 120)")
    add_mode(p)

    p = add("cut", cmd_cut)
    p.add_argument("--seconds", type=int_range(1, 600), required=True, help="how long the ports stay blocked, 1 to 600")
    add_mode(p)
    p.add_argument("--lead", type=int, default=15, help="seconds of picture before the cut (default 15)")
    p.add_argument("--tail", type=int, default=25, help="seconds the client runs after the cut (default 25)")

    p = add("connect-times", cmd_connect_times)
    p.add_argument("--count", type=int_range(1, 30), default=5, help="connects per series, 1 to 30 (default 5)")
    add_mode(p)

    p = add("limited-link", cmd_limited_link)
    add_mode(p)
    p.add_argument("--rate-mbit", type=float, default=5.0, help="the link's rate; 0 for no limit (default 5)")
    p.add_argument("--delay-ms", type=int, default=10, help="delay each way (default 10)")
    p.add_argument("--queue-ms", type=int, default=50, help="the relay's queue (default 50)")
    p.add_argument("--seconds", type=int, default=40, help="how long the client runs (default 40)")

    add("unblock", cmd_unblock)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except LabError as e:
        print(f"error: {e}", file=sys.stderr, flush=True)
        return 1
    except KeyboardInterrupt:
        print("interrupted", file=sys.stderr, flush=True)
        return 130


if __name__ == "__main__":
    sys.exit(main())
