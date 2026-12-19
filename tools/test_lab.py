"""Unit tests for tools/lab.py: only the pure pieces, no network and no test host.

    python -m unittest discover -s tools -p "test_lab.py"
"""

import base64
import datetime as dt
import hashlib
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import lab  # noqa: E402

UTC = dt.timezone.utc
TOOLS = Path(__file__).resolve().parent
REPO = TOOLS.parent

FULL_SETTINGS = """\
host = "testhost"
address = "192.0.2.10"
ssh_user = "Administrator"
ssh_key = "~/.ssh/testhost_ed25519"
test_user = "test"
"""


def write(path: Path, text: str, newline: str = "\n") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8", newline=newline) as f:
        f.write(text)
    return path


def settings() -> "lab.Settings":
    return lab.Settings(
        host="testhost",
        address="192.0.2.10",
        ssh_user="Administrator",
        ssh_key=Path("C:/keys/testhost_ed25519"),
        test_user="test",
        password_file=Path("C:/nowhere/rdp_host.txt"),
    )


class SettingsTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)

    def tearDown(self):
        self.dir.cleanup()

    def test_full_file(self):
        path = write(self.root / "lab.toml", FULL_SETTINGS)
        s = lab.load_settings(path, repo_root=self.root)
        self.assertEqual(s.host, "testhost")
        self.assertEqual(s.address, "192.0.2.10")
        self.assertEqual(s.ssh_user, "Administrator")
        self.assertEqual(s.test_user, "test")
        self.assertEqual(s.ssh_key, Path.home() / ".ssh" / "testhost_ed25519")
        self.assertEqual(s.password_file, self.root / "rdp_host.txt")

    def test_password_file_relative_to_repo_and_tilde(self):
        path = write(self.root / "lab.toml", FULL_SETTINGS + 'password_file = "secrets/pw.txt"\n')
        self.assertEqual(lab.load_settings(path, repo_root=self.root).password_file, self.root / "secrets" / "pw.txt")
        path = write(self.root / "lab.toml", FULL_SETTINGS + 'password_file = "~/pw.txt"\n')
        self.assertEqual(lab.load_settings(path, repo_root=self.root).password_file, Path.home() / "pw.txt")

    def test_missing_file_names_the_example(self):
        with self.assertRaises(lab.LabError) as caught:
            lab.load_settings(self.root / "lab.toml", repo_root=self.root)
        message = str(caught.exception)
        self.assertIn("tools/lab.example.toml", message)
        self.assertNotIn("\n", message)

    def test_missing_key_names_key_and_example(self):
        path = write(self.root / "lab.toml", FULL_SETTINGS.replace('test_user = "test"\n', ""))
        with self.assertRaises(lab.LabError) as caught:
            lab.load_settings(path, repo_root=self.root)
        message = str(caught.exception)
        self.assertIn("test_user", message)
        self.assertIn("tools/lab.example.toml", message)
        self.assertNotIn("\n", message)

    def test_example_file_loads(self):
        s = lab.load_settings(TOOLS / "lab.example.toml", repo_root=self.root)
        self.assertEqual(s.host, "testhost")
        self.assertEqual(s.address, "192.0.2.10")

    def test_standalone_cert_built_from_test_user(self):
        s = settings()
        self.assertEqual(lab.mode_config("standalone", s).cert, r"C:\Users\test\AppData\Local\rmstsc-server\server-cert.pem")
        self.assertEqual(lab.mode_config("service", s).cert, r"C:\ProgramData\rmstsc-server\server-cert.pem")
        self.assertEqual((lab.mode_config("standalone", s).tcp_port, lab.mode_config("standalone", s).quic_port), (3390, 4390))
        self.assertEqual((lab.mode_config("service", s).tcp_port, lab.mode_config("service", s).quic_port), (3391, 4391))


class PasswordTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)

    def tearDown(self):
        self.dir.cleanup()

    def test_pass_line_with_colons_and_spaces(self):
        path = write(self.root / "pw.txt", "host: example\npass: a:b c \nuser: x\n")
        self.assertEqual(lab.read_password(path), " a:b c ")

    def test_crlf(self):
        path = write(self.root / "pw.txt", "user: x\npass:s3cret:1\n", newline="\r\n")
        self.assertEqual(lab.read_password(path), "s3cret:1")

    def test_key_is_trimmed_and_needs_text_before_colon(self):
        path = write(self.root / "pw.txt", ":nothing\n  pass  :value\n")
        self.assertEqual(lab.read_password(path), "value")

    def test_missing_line(self):
        path = write(self.root / "pw.txt", "user: x\npassword: nope\n")
        with self.assertRaises(lab.LabError) as caught:
            lab.read_password(path)
        self.assertIn("'pass:'", str(caught.exception))
        self.assertNotIn("nope", str(caught.exception))

    def test_missing_file(self):
        with self.assertRaises(lab.LabError) as caught:
            lab.read_password(self.root / "rdp_host.txt")
        self.assertIn("rdp_host.txt is missing", str(caught.exception))

    def test_password_only_in_the_childs_environment(self):
        secret = "x-very:secret value-x"
        path = write(self.root / "pw.txt", f"pass:{secret}\n")
        out = self.root / "child.out"
        err = self.root / "child.err"
        # The child compares a hash, so the value itself is in no argument.
        digest = hashlib.sha256(secret.encode()).hexdigest()
        code = (
            "import hashlib, os; v = os.environ.get('RMSTSC_PASSWORD'); "
            "print('unset' if v is None else ('set' if hashlib.sha256(v.encode()).hexdigest() == %r else 'wrong'))" % digest
        )
        self.assertNotIn("RMSTSC_PASSWORD", os.environ)
        process = lab.start_with_password(sys.executable, ["-c", code], err, out, path)
        self.assertNotIn("RMSTSC_PASSWORD", os.environ)
        self.assertEqual(process.wait(30), 0)
        self.assertEqual(out.read_text().strip(), "set")
        self.assertNotIn("RMSTSC_PASSWORD", os.environ)
        args = process.args if isinstance(process.args, list) else [process.args]
        self.assertFalse(any(secret in str(a) for a in args))
        self.assertNotIn(secret, repr(process))


class RemoteTests(unittest.TestCase):
    BOOTSTRAP = (
        "$ProgressPreference = 'SilentlyContinue'; $s = [Console]::In.ReadToEnd(); try { & ([scriptblock]::Create($s)) } "
        "catch { [Console]::Error.WriteLine($_.ToString()); exit 1 }; exit 0"
    )
    # [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($bootstrap)) of the old
    # common.ps1, computed by PowerShell 7.6 before the scripts were removed.
    ENCODED = (
        "JABQAHIAbwBnAHIAZQBzAHMAUAByAGUAZgBlAHIAZQBuAGMAZQAgAD0AIAAnAFMAaQBsAGUAbgB0AGwAeQBDAG8AbgB0AGkAbgB1AGUAJwA7ACAAJABzACAA"
        "PQAgAFsAQwBvAG4AcwBvAGwAZQBdADoAOgBJAG4ALgBSAGUAYQBkAFQAbwBFAG4AZAAoACkAOwAgAHQAcgB5ACAAewAgACYAIAAoAFsAcwBjAHIAaQBwAHQA"
        "YgBsAG8AYwBrAF0AOgA6AEMAcgBlAGEAdABlACgAJABzACkAKQAgAH0AIABjAGEAdABjAGgAIAB7ACAAWwBDAG8AbgBzAG8AbABlAF0AOgA6AEUAcgByAG8A"
        "cgAuAFcAcgBpAHQAZQBMAGkAbgBlACgAJABfAC4AVABvAFMAdAByAGkAbgBnACgAKQApADsAIABlAHgAaQB0ACAAMQAgAH0AOwAgAGUAeABpAHQAIAAwAA=="
    )

    def test_ps_literal(self):
        self.assertEqual(lab.ps_literal("abc"), "'abc'")
        self.assertEqual(lab.ps_literal("it's"), "'it''s'")
        self.assertEqual(lab.ps_literal(""), "''")
        self.assertEqual(lab.ps_literal('a "b" $c `d'), "'a \"b\" $c `d'")
        self.assertEqual(lab.ps_literal("x\u2019y"), "'x\u2019\u2019y'")

    def test_bootstrap(self):
        self.assertEqual(lab.BOOTSTRAP, self.BOOTSTRAP)
        self.assertEqual(base64.b64decode(lab.encoded_bootstrap()).decode("utf-16-le"), self.BOOTSTRAP)
        self.assertEqual(lab.encoded_bootstrap(), self.ENCODED)

    def test_remote_sends_script_on_stdin(self):
        calls = []

        def fake(args, stdin=None, *, shielded=False):
            calls.append((args, stdin, shielded))
            return 0, b"one\r\ntwo\r\n"

        with mock.patch.object(lab, "run_command", fake):
            out = lab.remote(settings(), "'hello'")
        self.assertEqual(out, ["one", "two"])
        args, stdin, shielded = calls[0]
        self.assertEqual(
            args,
            [
                r"C:\Windows\System32\OpenSSH\ssh.exe", "-i", str(Path("C:/keys/testhost_ed25519")),
                "-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
                "Administrator@testhost",
                "powershell -NoProfile -NonInteractive -EncodedCommand " + self.ENCODED,
            ],
        )
        self.assertEqual(stdin.decode("utf-8"), "$ProgressPreference = 'SilentlyContinue'\n$ErrorActionPreference = 'Stop'\n'hello'\n")
        self.assertFalse(shielded)

    def test_remote_failure(self):
        with mock.patch.object(lab, "run_command", lambda *a, **k: (3, b"")):
            with self.assertRaises(lab.LabError) as caught:
                lab.remote(settings(), "x")
            self.assertIn("exit 3", str(caught.exception))
            self.assertEqual(lab.remote(settings(), "x", allow_failure=True), [])

    def test_copy_to_host(self):
        calls = []
        with mock.patch.object(lab, "run_command", lambda args, stdin=None, **k: calls.append(args) or (0, b"")):
            lab.copy_to_host(settings(), Path("C:/pkg"), "C:/rmstsc/handcheck/package", recurse=True)
        self.assertEqual(
            calls[0],
            [
                r"C:\Windows\System32\OpenSSH\scp.exe", "-i", str(Path("C:/keys/testhost_ed25519")),
                "-o", "PreferredAuthentications=publickey", "-o", "BatchMode=yes", "-q", "-r",
                str(Path("C:/pkg")), "Administrator@testhost:C:/rmstsc/handcheck/package",
            ],
        )

    def test_block_script(self):
        script = lab.block_script(tcp=[3390], udp=[3390, 4390], watchdog_seconds=146)
        self.assertIn(
            "New-NetFirewallRule -Name 'rmstsc-handcheck-cut-In-TCP' -DisplayName 'rmstsc-handcheck-cut-In-TCP' "
            "-Group 'rmstsc-handcheck-cut' -Direction Inbound -Action Block -Protocol TCP -LocalPort 3390 | Out-Null",
            script,
        )
        self.assertIn("-Direction Outbound -Action Block -Protocol UDP -LocalPort 3390,4390 | Out-Null", script)
        self.assertIn("New-ScheduledTaskTrigger -Once -At (Get-Date).AddSeconds(146)", script)
        self.assertIn(
            "-Argument '-NoProfile -NonInteractive -Command \"Remove-NetFirewallRule -Group ''rmstsc-handcheck-cut'' "
            "-ErrorAction SilentlyContinue; Unregister-ScheduledTask -TaskName ''rmstsc-handcheck-unblock'' "
            "-Confirm:$false -ErrorAction SilentlyContinue\"'",
            script,
        )
        only_udp = lab.block_script(tcp=[], udp=[4391], watchdog_seconds=420)
        self.assertNotIn("TCP", only_udp)
        self.assertEqual(only_udp.count("New-NetFirewallRule"), 2)

    def test_motion_writer_is_written_with_crlf(self):
        import re
        script = lab.motion_script(settings(), "full")
        payload = re.search(r"FromBase64String\('([A-Za-z0-9+/=]+)'\)", script).group(1)
        writer = base64.b64decode(payload).decode("ascii")
        self.assertEqual(writer, lab.MOTION_WRITERS["full"].replace("\n", "\r\n"))
        self.assertIn("'motion (Full) running in session '", script)
        self.assertIn("-UserId 'test' -LogonType Interactive", script)
        self.assertIn("-Argument '/c start \"rmstsc motion\" /max  powershell.exe", script)
        self.assertIn("-Argument '/c start \"rmstsc motion\"  powershell.exe", lab.motion_script(settings(), "scroll"))

    def test_dotnet_ticks(self):
        self.assertEqual(lab.dotnet_ticks(dt.datetime(1970, 1, 1, tzinfo=UTC)), 621355968000000000)
        self.assertEqual(lab.dotnet_ticks(dt.datetime(1970, 1, 1, 0, 0, 0, 1, tzinfo=UTC)), 621355968000000010)


class ClientArgumentsTests(unittest.TestCase):
    def test_default_own_transport(self):
        args = lab.client_arguments(settings(), "standalone", "ab" * 32, Path("C:/run/metrics.json"), 120)
        self.assertEqual(
            args,
            [
                "192.0.2.10", "--port", "3390", "--user", "test", "--cert-sha256", "ab" * 32,
                "--metrics", str(Path("C:/run/metrics.json")), "--duration", "120", "--h264", "--log-graphics",
                "--own-transport",
            ],
        )

    def test_service_port(self):
        args = lab.client_arguments(settings(), "service", "f" * 64, "m.json", 4)
        self.assertEqual(args[:3], ["192.0.2.10", "--port", "3391"])

    def test_no_own_transport(self):
        args = lab.client_arguments(settings(), "service", "f" * 64, "m.json", 4, no_own_transport=True)
        self.assertEqual(args[-1], "--no-own-transport")
        self.assertNotIn("--own-transport", args)
        self.assertNotIn("--quic-port", args)

    def test_relay_host_ports_and_quic_port(self):
        args = lab.client_arguments(settings(), "standalone", "f" * 64, "m.json", 40, target_host="127.0.0.1", port=50001, quic_port=50002)
        self.assertEqual(args[:3], ["127.0.0.1", "--port", "50001"])
        self.assertEqual(args[-3:], ["--own-transport", "--quic-port", "50002"])

    def test_quic_port_ignored_without_own_transport(self):
        args = lab.client_arguments(settings(), "standalone", "f" * 64, "m.json", 40, quic_port=50002, no_own_transport=True)
        self.assertNotIn("--quic-port", args)


class LogAndFormatTests(unittest.TestCase):
    def test_parse_client_log_with_ansi(self):
        lines = lab.parse_client_log([
            "\x1b[2m2026-12-19T10:00:01.123456Z\x1b[0m \x1b[32m INFO\x1b[0m rmstsc: connected",
            "not a log line",
            "2026-12-19T10:00:02Z  WARN rmstsc: paused: no packets",
            "2026-12-19T10:00:03.5Z DEBUG ironrdp_egfx: rmstsc_frames window_ms=1000 graphics_frames=60",
        ])
        self.assertEqual(len(lines), 3)
        self.assertEqual(lines[0].time, dt.datetime(2026, 12, 19, 10, 0, 1, 123456, tzinfo=UTC))
        self.assertEqual(lines[0].level, "INFO")
        self.assertEqual(lines[0].text, "rmstsc: connected")
        self.assertEqual(lines[1].time, dt.datetime(2026, 12, 19, 10, 0, 2, tzinfo=UTC))
        self.assertEqual(lines[1].level, "WARN")
        self.assertEqual(lines[2].time, dt.datetime(2026, 12, 19, 10, 0, 3, 500000, tzinfo=UTC))

    def test_nanoseconds_are_truncated(self):
        (line,) = lab.parse_client_log(["2026-12-19T10:00:01.123456789Z INFO x"])
        self.assertEqual(line.time.microsecond, 123456)

    def test_read_client_log_missing_file(self):
        self.assertEqual(lab.read_client_log(Path(tempfile.gettempdir()) / "lab-no-such-log.log"), [])

    def test_find_after_is_case_insensitive(self):
        lines = lab.parse_client_log([
            "2026-12-19T10:00:01Z INFO Connected",
            "2026-12-19T10:00:05Z INFO session resumed",
        ])
        t0 = dt.datetime(2026, 12, 19, 10, 0, 0, tzinfo=UTC)
        self.assertEqual(lab.find_after(lines, t0, r"\bconnected$"), lines[0].time)
        self.assertEqual(lab.find_after(lines, lines[0].time + dt.timedelta(seconds=1), r"\bresumed$"), lines[1].time)
        self.assertIsNone(lab.find_after(lines, None, "x"))
        self.assertIsNone(lab.find_after(lines, t0, "nothing"))

    def test_median(self):
        self.assertEqual(lab.median([]), "")
        self.assertEqual(lab.median([3]), 3.0)
        self.assertEqual(lab.median([5, 1, 3]), 3.0)
        self.assertEqual(lab.median([4, 1, 3, 2]), 2.5)

    def test_format_seconds(self):
        a = dt.datetime(2026, 12, 19, 10, 0, 0, tzinfo=UTC)
        self.assertEqual(lab.format_seconds(a, a + dt.timedelta(milliseconds=2840)), "2.8 s")
        self.assertEqual(lab.format_seconds(a, a + dt.timedelta(seconds=1234.56)), "1,234.6 s")
        self.assertEqual(lab.format_seconds(None, a), "-")
        self.assertEqual(lab.format_seconds(a, None), "-")

    def test_format_number_and_ps_str(self):
        self.assertEqual(lab.fmt_n("", 1), "")
        self.assertEqual(lab.fmt_n(None, 0), "")
        self.assertEqual(lab.fmt_n(1234.567, 0), "1,235")
        self.assertEqual(lab.fmt_n(33.96, 1), "34.0")
        self.assertEqual(lab.ps_str(5.0), "5")
        self.assertEqual(lab.ps_str(2.5), "2.5")
        self.assertEqual(lab.ps_str(None), "")
        self.assertEqual(lab.ps_str([1, 2.0]), "1, 2")

    def test_time_formats(self):
        t = dt.datetime(2026, 12, 19, 10, 2, 3, 987654, tzinfo=UTC)
        self.assertEqual(lab.fmt_time(t, 3), "10:02:03.987")
        self.assertEqual(lab.fmt_time(t, 1), "10:02:03.9")
        self.assertEqual(lab.round_trip_time(t), "2026-12-19T10:02:03.9876540Z")


class CompareTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.root = Path(self.dir.name)
        self.before = self.root / "before"
        self.after = self.root / "after"
        for d in (self.before, self.after):
            write(d / "01-same.txt", "a\nb\n")
            write(d / "taken.txt", f"taken {d.name}\n")

    def tearDown(self):
        self.dir.cleanup()

    def test_same(self):
        write(self.before / "info-sessions.txt", "x\n")
        write(self.after / "info-sessions.txt", "y\n")
        lines, code = lab.compare_snapshots("before", "after", root=self.root)
        self.assertEqual(code, 0)
        self.assertEqual(lines[-1], "1 of 1 comparisons the same (before -> after)")
        self.assertIn(f"{'01-same.txt':<32} SAME", lines)
        self.assertIn(f"{'info-sessions.txt':<32} DIFFERENT, 2 lines (informational)", lines)
        self.assertFalse(any(line.startswith("taken.txt") for line in lines))

    def test_different_and_missing(self):
        write(self.before / "02-diff.txt", "keep\nold\n")
        write(self.after / "02-diff.txt", "keep\nnew\n", newline="\r\n")
        write(self.before / "03-gone.txt", "z\n")
        write(self.before / "info-tasks.txt", "t\n")
        write(self.after / "info-tasks.txt", "t\n")
        lines, code = lab.compare_snapshots(str(self.before), str(self.after), root=self.root / "nowhere")
        self.assertEqual(code, 1)
        self.assertIn(f"{'02-diff.txt':<32} DIFFERENT, 2 lines", lines)
        self.assertIn("    > new", lines)
        self.assertIn("    < old", lines)
        self.assertIn(f"{'03-gone.txt':<32} MISSING in after", lines)
        self.assertIn(f"{'info-tasks.txt':<32} SAME (informational)", lines)
        self.assertEqual(lines[-1], f"1 of 3 comparisons the same ({self.before} -> {self.after})")

    def test_case_sensitive_and_long_lines(self):
        write(self.before / "02-diff.txt", "Value\n" + "x" * 200 + "\n")
        write(self.after / "02-diff.txt", "value\n")
        lines, code = lab.compare_snapshots("before", "after", root=self.root, max_lines=3)
        self.assertEqual(code, 1)
        self.assertEqual(lines[2:5], ["    > value", "    < Value", "    < " + "x" * 160 + "..."])
        lines, _ = lab.compare_snapshots("before", "after", root=self.root, max_lines=2)
        self.assertIn("    ... 1 more", lines)

    def test_unknown_snapshot(self):
        with self.assertRaises(lab.LabError) as caught:
            lab.compare_snapshots("nope", "after", root=self.root)
        self.assertIn("no snapshot 'nope'", str(caught.exception))

    def test_main_exit_code(self):
        with mock.patch.object(lab, "SNAPSHOTS", self.root), mock.patch("builtins.print"):
            self.assertEqual(lab.main(["compare", "--before", "before", "--after", "after"]), 0)
            write(self.after / "01-same.txt", "a\nc\n")
            self.assertEqual(lab.main(["compare", "--before", "before", "--after", "after"]), 1)


class ParserTests(unittest.TestCase):
    def parse(self, *argv):
        return lab.build_parser().parse_args(list(argv))

    def test_defaults(self):
        a = self.parse("deploy")
        self.assertEqual((a.skip_build, a.restore), (False, False))
        self.assertTrue(self.parse("deploy", "--restore").restore)
        self.assertEqual(self.parse("service-install").package, "")
        self.assertFalse(self.parse("service-uninstall").no_standalone)
        a = self.parse("snapshot", "--name", "before-service")
        self.assertEqual((a.name, a.force), ("before-service", False))
        a = self.parse("compare", "--before", "a", "--after", "b")
        self.assertEqual((a.before, a.after, a.max_lines), ("a", "b", 25))
        self.assertEqual(self.parse("motion", "full").kind, "full")
        self.assertEqual(self.parse("motion", "Scroll").kind, "scroll")
        self.assertEqual(self.parse("motion", "stop").kind, "stop")
        a = self.parse("window")
        self.assertEqual((a.mode, a.extra), ("standalone", []))
        a = self.parse("headless")
        self.assertEqual((a.seconds, a.mode), (120, "standalone"))
        a = self.parse("cut", "--seconds", "26")
        self.assertEqual((a.seconds, a.mode, a.lead, a.tail), (26, "standalone", 15, 25))
        a = self.parse("cut", "--seconds", "96", "--mode", "Service")
        self.assertEqual(a.mode, "service")
        a = self.parse("connect-times")
        self.assertEqual((a.count, a.mode), (5, "standalone"))
        a = self.parse("limited-link")
        self.assertEqual((a.mode, a.rate_mbit, a.delay_ms, a.queue_ms, a.seconds), ("standalone", 5.0, 10, 50, 40))
        self.assertEqual(self.parse("limited-link", "--rate-mbit", "0").rate_mbit, 0.0)
        self.assertEqual(self.parse("unblock").command, "unblock")

    def test_window_extras_with_leading_dashes(self):
        a = self.parse("window", "--mode", "service", "--", "--no-own-transport", "--width", "1280")
        self.assertEqual(a.mode, "service")
        self.assertEqual(lab.window_extras(a), ["--no-own-transport", "--width", "1280"])
        self.assertEqual(lab.window_extras(self.parse("window", "--", "--no-own-transport")), ["--no-own-transport"])

    def test_ranges_and_required(self):
        with mock.patch("sys.stderr"):
            for argv in (
                ["cut"],
                ["cut", "--seconds", "0"],
                ["cut", "--seconds", "601"],
                ["headless", "--seconds", "9"],
                ["connect-times", "--count", "31"],
                ["snapshot"],
                ["snapshot", "--name", "bad name"],
                ["motion", "sideways"],
                ["window", "--mode", "other"],
            ):
                with self.subTest(argv=argv), self.assertRaises(SystemExit):
                    self.parse(*argv)


class GuardTests(unittest.TestCase):
    def test_no_machine_details(self):
        for path in (TOOLS / "lab.py", TOOLS / "lab.example.toml", REPO / "docs" / "hand-checks" / "plan7.md"):
            text = path.read_text(encoding="utf-8").lower()
            with self.subTest(path=path.name):
                self.assertNotIn("nuck" + "10", text)
                self.assertNotIn("192" + ".168.", text)

    def test_never_names_the_windows_listener(self):
        text = (TOOLS / "lab.py").read_text(encoding="utf-8")
        self.assertNotIn("RDP-" + "Tcp", text)
        self.assertNotIn("33" + "89", text)


if __name__ == "__main__":
    unittest.main()
