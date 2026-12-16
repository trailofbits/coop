#!/usr/bin/env python3
"""Regression tests for VM integration probes, without booting a VM."""
import http.server
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import unittest

SOURCE = (Path(__file__).parent / "integration.sh").read_text()


def functions(*names):
    return "\n".join(
        re.search(r"^" + name + r"\(\) \{\n.*?^\}", SOURCE, re.M | re.S)[0]
        for name in names
    )


def shell(script, *, bash="bash", **env):
    return subprocess.run(
        [bash, "-c", script], env={**os.environ, **env},
        capture_output=True, text=True, timeout=45,
    )


class ProbeTests(unittest.TestCase):
    def test_runner_uses_reported_binary_and_skips_stale_proxy(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / "tests"
            scripts.mkdir()
            for name in ("run-integration.sh", "build-binary.sh"):
                (scripts / name).write_bytes(Path(__file__).with_name(name).read_bytes())
            cargo = root / "cargo"
            cargo.write_text("""#!/usr/bin/env python3
import json, os, sys
name = sys.argv[sys.argv.index('--bin') + 1]
if name == 'coop-proxy' and os.environ['FAIL_PROXY'] == '1':
    sys.exit(1)
print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': name},
                  'executable': os.path.join(os.environ['OUTPUT'], name)}))
""")
            cargo.chmod(0o755)
            harness = scripts / "integration.sh"
            harness.write_text("""#!/bin/bash
set -eu
[[ "$1" == --binary && "$(cat "$2")" == current ]]
if [[ -e "$(dirname "$2")/coop-proxy" ]]; then echo with-proxy; else echo no-proxy; fi
""")
            harness.chmod(0o755)
            output = root / "custom target"
            output.mkdir()
            (output / "coop").write_text("current")
            (output / "coop-proxy").touch()
            for failure, expected in (("0", "with-proxy"), ("1", "no-proxy")):
                result = subprocess.run(
                    ["bash", str(scripts / "run-integration.sh")], capture_output=True,
                    text=True, timeout=10, env={**os.environ, "PATH": f"{root}:{os.environ['PATH']}",
                                                "OUTPUT": str(output), "FAIL_PROXY": failure,
                                                "TEST_FULL": "0"})
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout.splitlines()[-1], expected)
                self.assertTrue((output / "coop-proxy").exists())

    def test_fingerprint_uses_go_version_subcommand(self):
        with tempfile.TemporaryDirectory() as root:
            tmpdir = Path(root) / "work"
            tmpdir.mkdir()
            result = shell(functions("test_guest_fingerprint") + '''
set -euo pipefail
pass() { :; }
guest_exec() {
    case "$*" in
        "go version") echo "go version go1.25.0 linux/arm64" ;;
        "git --version") echo "git version 2.50.0" ;;
        *) return 1 ;;
    esac
}
test_guest_fingerprint
''', tmpdir=str(tmpdir))
            self.assertEqual(result.returncode, 0, result.stderr)
            lines = (tmpdir / "fingerprint.txt").read_text().splitlines()
            self.assertIn("go=go version go1.25.0 linux/arm64", lines)
            self.assertIn("git=git version 2.50.0", lines)
            self.assertIn("rustc=not installed", lines)

    def test_web_editor_reports_launch_when_kill_probe_fails(self):
        source = (Path(__file__).parent.parent / "scripts/guest/web-editor.sh").read_text()
        observe = re.search(r"^observe_launch\(\) \{\n.*?^\}", source, re.M | re.S)[0]
        running = re.search(r"^launch_child_running\(\) \{\n.*?^\}", source, re.M | re.S)[0]
        launch_loop = re.search(r'^while .*"\$child".*; do\n.*?^done$', source, re.M | re.S)[0]
        with tempfile.TemporaryDirectory() as directory:
            script = "set -euo pipefail\n" + observe + "\n" + running + '''
launch_marker=$LAUNCH_MARKER
service_started=0
stage=systemd_launch
reason=launch_failed
ready=1
launch_started=$SECONDS
lease() { builtin kill "$child" 2>/dev/null || true; }
# Simulate the service marker appearing as the launcher is polled.
jobs() { : > "$launch_marker"; builtin jobs "$@"; }
kill() { return 1; }
sleep 10 & child=$!
trap 'builtin kill "$child" 2>/dev/null || true' EXIT
! kill -0 "$child"
''' + launch_loop + '''
[[ $service_started == 1 && $stage == code_server ]]
wait "$child" || true
'''
            result = shell(script, LAUNCH_MARKER=str(Path(directory) / "launched"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "launched\n")

    def test_web_editor_lease_reads_single_byte_without_line_framing(self):
        source = (Path(__file__).parent.parent / "scripts/guest/web-editor.sh").read_text()
        lease = re.search(r"^lease\(\) \{\n.*?^\}", source, re.M | re.S)[0]
        fixture = "set -euo pipefail\nlease_deadline=$((SECONDS + 15))\n" + lease
        # A real pipe carrying a byte without a newline must renew the lease.
        received = subprocess.run(["bash", "-c", fixture + "\nlease\nprintf 'continued\\n'\n"],
                                  input="a", capture_output=True, text=True, timeout=3)
        self.assertEqual(received.returncode, 0, received.stderr)
        self.assertEqual(received.stdout, "continued\n")

        # Inject the Linux timed-read status. macOS Bash reports timeout as 1.
        timeout_then_byte = fixture + '''
read() {
    [[ $1 == -r && $2 == -n && $3 == 1 && $4 == -t && $5 == 1 && $6 == heartbeat ]] || exit 90
    if [[ ${reads:-0} == 0 ]]; then reads=1; heartbeat=; return 142; fi
    heartbeat=a; return 0
}
lease
lease
printf 'continued\n'
'''
        resumed = shell(timeout_then_byte)
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        self.assertEqual(resumed.stdout, "continued\n")

        for status in (0, 142):
            with self.subTest(status=status):
                valid = shell(fixture + f'''
lease_deadline=0
read() {{ heartbeat=a; return {status}; }}
lease
((lease_deadline > SECONDS))
printf 'continued\n'
''')
                self.assertEqual(valid.returncode, 0, valid.stderr)
                self.assertEqual(valid.stdout, "continued\n")

        for heartbeat in ("x", "", "alive"):
            with self.subTest(heartbeat=heartbeat):
                rejected = shell(fixture + f'''
read() {{ heartbeat={heartbeat}; return 0; }}
lease
''')
                self.assertEqual(rejected.returncode, 0, rejected.stderr)
                self.assertEqual(rejected.stdout, "cancelled lease_bad_heartbeat\n")

        invalid_timeout = shell(fixture + '''
read() { heartbeat=x; return 142; }
lease
''')
        self.assertEqual(invalid_timeout.returncode, 0, invalid_timeout.stderr)
        self.assertEqual(invalid_timeout.stdout, "cancelled lease_bad_heartbeat\n")

        eof = subprocess.run(["bash", "-c", fixture + "\nlease\n"],
                             stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=3)
        self.assertEqual(eof.returncode, 0, eof.stderr)
        self.assertEqual(eof.stdout, "cancelled lease_stdin_eof\n")

        expired = fixture.replace("lease_deadline=$((SECONDS + 15))", "lease_deadline=0") + '''
read() { return 142; }
lease
'''
        stopped = subprocess.run(["bash", "-c", expired], stdin=subprocess.DEVNULL,
                                 capture_output=True, text=True, timeout=3)
        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertEqual(stopped.stdout, "cancelled lease_expired\n")

    def test_codex_code_mode_host_requires_a_completed_handshake(self):
        with tempfile.TemporaryDirectory(prefix="codex probe ") as directory:
            host = Path(directory) / "codex-code-mode-host"
            host.write_text('''#!/usr/bin/env python3
import json
import os
import struct
import sys

request = sys.stdin.buffer.read()
mode = os.environ["HOST_MODE"]
settings = bytes.fromhex("000000040000000000")
ack = bytes.fromhex("000000040100000000")
preface = bytes.fromhex("505249202a20485454502f322e300d0a0d0a534d0d0a0d0a")
if mode.startswith("http2") and request.startswith(preface):
    sys.stdout.buffer.write(settings)
    if mode in ("http2-ready", "http2-truncated") and request.endswith(settings):
        sys.stdout.buffer.write(ack)
        if mode == "http2-truncated":
            sys.stdout.buffer.write(bytes.fromhex("000001000000000000"))
elif mode.startswith("legacy") and len(request) >= 4:
    length = struct.unpack("<I", request[:4])[0]
    if length == len(request) - 4 and b"connection/hello" in request[4:]:
        kind = "connection/ready" if mode == "legacy-ready" else "connection/error"
        response = json.dumps({"type": kind, "selectedVersion": 1}).encode()
        sys.stdout.buffer.write(struct.pack("<I", len(response)) + response)
elif mode == "exit-error":
    print("fixture-host-error", file=sys.stderr)
    sys.exit(1)
''')
            host.chmod(0o755)
            timeout = Path(directory) / "timeout"
            timeout.write_text('#!/bin/sh\nshift\nexec "$@"\n')
            timeout.chmod(0o755)
            fragment = functions("check_codex_code_mode_host").replace(
                "host=/usr/local/bin/codex-code-mode-host", 'host="$FIXTURE_HOST"')
            fixture = fragment + '''
                coop_exec() {
                    [[ ${TRANSPORT_FAIL:-0} == 1 ]] && return 1
                    "$@" 2>/dev/null
                }
                pass() { echo "PASS $*"; }
                fail() { echo "FAIL $*"; }
                check_codex_code_mode_host
            '''
            for mode in ("http2-ready", "legacy-ready", "http2-no-ack",
                         "http2-truncated",
                         "legacy-error", "exit-zero", "exit-error", "transport-error"):
                with self.subTest(mode=mode):
                    result = shell(fixture, HOST_MODE=mode, FIXTURE_HOST=str(host),
                                   TRANSPORT_FAIL="1" if mode == "transport-error" else "0",
                                   PATH=directory + os.pathsep + os.environ["PATH"])
                    self.assertEqual(result.returncode, 0, result.stderr)
                    expected = "PASS" if mode.endswith("ready") else "FAIL"
                    self.assertTrue(result.stdout.startswith(expected), result.stdout)
                    if expected == "FAIL":
                        self.assertIn("Neither HTTP/2 nor legacy handshake probe succeeded",
                                      result.stdout)
                    if mode == "exit-error":
                        self.assertNotIn("fixture-host-error", result.stdout + result.stderr)

    def test_untrack_instance_handles_an_empty_array_with_nounset(self):
        result = shell('set -eu\n' + functions("untrack_instance") + '''
            STARTED_INSTANCES=()
            untrack_instance absent
            STARTED_INSTANCES=(first second)
            untrack_instance first
            [[ "${STARTED_INSTANCES[0]}" == second ]]
            untrack_instance second
            untrack_instance absent
            printf 'untracked\\n'
        ''', bash="/bin/bash")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "untracked\n")

    def test_cleanup_requires_a_summary_and_preserves_exit_status(self):
        fixture = 'set -eu\n' + functions("summary", "cleanup") + '''
            STARTED_INSTANCES=()
            SKIPPED=()
            pass_count=0
            fail_count=0
            skip_count=0
            suite_summary_complete=0
            trap cleanup EXIT
        '''
        for command, expected_status, early_exit in [
            ("exit 0", 1, True),
            ("summary", 0, False),
            ("fail_count=1; summary", 1, False),
            ("exit 7", 7, False),
        ]:
            with self.subTest(command=command):
                result = shell(fixture + command, bash="/bin/bash")
                self.assertEqual(result.returncode, expected_status,
                                 result.stdout + result.stderr)
                self.assertEqual("exited before its summary" in result.stderr,
                                 early_exit, result.stderr)

    def test_grok_binary_requirement_tracks_rebuilt_image(self):
        fixture = functions("test_grok_bin_path") + '''
            pass() { pass_count=$((pass_count + 1)); }
            fail() { fail_count=$((fail_count + 1)); }
            skip() { skip_count=$((skip_count + 1)); }
            guest_exec() {
                case "$*" in
                    "test -x /home/ubuntu/.grok/bin/grok") [[ "$PRESENT" == 1 ]];;
                    "readlink /usr/local/bin/grok") echo /home/ubuntu/.grok/bin/grok;;
                    "printenv PATH") echo /home/ubuntu/.grok/bin:/usr/bin;;
                    "test -x /usr/local/bin/grok-yolo") return 0;;
                    "cat /usr/local/bin/grok-yolo") echo grok --always-approve;;
                    *) return 99;;
                esac
            }
            coop_exec() {
                [[ "$#" -eq 2 && "$1" == /home/ubuntu/.grok/bin/grok \
                    && "$2" == version ]] || return 99
                printf '%s\\n' "$VERSION"
                return "$VERSION_STATUS"
            }
            pass_count=0; fail_count=0; skip_count=0
            test_grok_bin_path
            printf 'COUNTS=%s,%s,%s\\n' "$pass_count" "$fail_count" "$skip_count"
        '''
        cases = [
            ("1", "0", "", "0", "0,1,0"),
            ("0", "0", "", "0", "0,0,1"),
            ("1", "1", "", "0", "5,1,0"),
            ("1", "1", "grok 1.2.3", "0", "6,0,0"),
            ("1", "1", "grok version 1.2.3-alpha.1", "0", "6,0,0"),
            ("1", "1", "grok 1.0.46 (2765805b9442)", "0", "6,0,0"),
            ("1", "1", "1.2.3", "0", "6,0,0"),
            ("1", "1", "grok 1.2", "0", "5,1,0"),
            ("1", "1", "Python 3.11.8", "0", "5,1,0"),
            ("1", "1", "error: latest is 1.2.3", "0", "5,1,0"),
            ("1", "1", "grok 1.2.3", "1", "5,1,0"),
        ]
        for full, present, version, status, expected in cases:
            with self.subTest(full=full, present=present, version=version,
                              status=status):
                result = shell(fixture, FULL=full, PRESENT=present,
                               VERSION=version, VERSION_STATUS=status)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("COUNTS=" + expected, result.stdout)

    def test_codex_installer_requires_complete_pair(self):
        installer = (Path(__file__).parent.parent / "scripts/guest/codex.sh").read_text()
        for download_status, install_status, launch_status, host_status, cli_only_profile in [
            (0, 0, 0, 0, False),
            (7, 0, 0, 0, False),
            (0, 9, 0, 0, False),
            (0, 0, 11, 0, False),
            (0, 0, 0, 1, False),
            (0, 0, 0, 0, True),
        ]:
            with self.subTest(download=download_status, install=install_status,
                              launch=launch_status, host=host_status,
                              cli_only_profile=cli_only_profile), \
                    tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                native = root / "guest/.local/bin/codex"
                native_host = root / "guest/.codex/packages/standalone/current/bin/codex-code-mode-host"
                system_bin = root / "bin"
                system_bin.mkdir()
                if cli_only_profile:
                    profile_cli = system_bin / "codex"
                    profile_cli.write_text("#!/bin/sh\necho codex-cli 0.0.0\n")
                    profile_cli.chmod(0o755)
                binary = root / "codex"
                binary.write_text('#!/bin/sh\necho codex-cli 1.2.3\nexit "$LAUNCH_STATUS"\n')
                host = root / "codex-code-mode-host"
                host.write_text("#!/bin/sh\nexit 0\n")
                upstream = root / "install.sh"
                upstream.write_text('''
                    set -eu
                    test "$INSTALL_STATUS" = 0 || exit "$INSTALL_STATUS"
                    mkdir -p "$(dirname "$NATIVE_BIN")"
                    cp "$FIXTURE_BINARY" "$NATIVE_BIN"
                    chmod +x "$NATIVE_BIN"
                    if test "$HOST_STATUS" = 0; then
                        mkdir -p "$(dirname "$NATIVE_HOST")"
                        cp "$FIXTURE_HOST" "$NATIVE_HOST"
                        chmod +x "$NATIVE_HOST"
                    fi
                ''')
                fragment = installer.replace("/home/${GUEST_USER}", str(root / "guest"))
                fragment = fragment.replace("/usr/local/bin", str(system_bin))
                result = shell('''
                    curl() {
                        test "$DOWNLOAD_STATUS" = 0 || return "$DOWNLOAD_STATUS"
                        while [[ "$1" != -o ]]; do shift; done
                        cp "$UPSTREAM_INSTALLER" "$2"
                    }
                    su() {
                        [[ "$1" == - && "$2" == ubuntu && "$3" == -c ]] || return 99
                        bash -c "$4"
                    }
                    mv() { shift; command mv -f "$@"; }
                ''' + fragment, GUEST_USER="ubuntu",
                    COOP_FORCE_INSTALL="" if cli_only_profile else "1",
                    DOWNLOAD_STATUS=str(download_status), INSTALL_STATUS=str(install_status),
                    LAUNCH_STATUS=str(launch_status), HOST_STATUS=str(host_status),
                    NATIVE_BIN=str(native), NATIVE_HOST=str(native_host),
                    FIXTURE_BINARY=str(binary), FIXTURE_HOST=str(host),
                    UPSTREAM_INSTALLER=str(upstream))
                self.assertEqual(result.returncode == 0,
                                 not (download_status or install_status or launch_status
                                      or host_status),
                                 result.stdout + result.stderr)
                link = system_bin / "codex"
                host_link = system_bin / "codex-code-mode-host"
                if download_status or install_status or host_status:
                    self.assertFalse(link.is_symlink())
                    self.assertFalse(host_link.is_symlink())
                else:
                    self.assertTrue(native.is_file())
                    self.assertTrue(native_host.is_file())
                    self.assertTrue(link.is_symlink())
                    self.assertTrue(host_link.is_symlink())
                    self.assertTrue(link.samefile(native))
                    self.assertTrue(host_link.samefile(native_host))
                self.assertFalse(list(system_bin.glob("codex.new.*")))
                self.assertFalse(list(system_bin.glob("codex-code-mode-host.new.*")))

    def test_codex_self_update_requires_a_version_change(self):
        for update_status, version_status, after, succeeds in [
            (0, 0, "codex-cli 0.154.0", True),
            (0, 0, "codex-cli 0.153.0", False),
            (1, 0, "codex-cli 0.154.0", False),
            (0, 1, "codex-cli 0.154.0", False),
            (0, 0, "", False),
        ]:
            with self.subTest(update=update_status, version=version_status, after=after):
                result = shell(functions("check_codex_self_update") + '''
                    current="codex-cli 0.153.0"
                    update_called=0
                    guest_exec() {
                        case "$*" in
                            "codex update")
                                update_called=1
                                current="$AFTER"
                                return "$UPDATE_STATUS" ;;
                            "codex --version")
                                printf '%s\\n' "$current"
                                return "$VERSION_STATUS" ;;
                            *) return 99 ;;
                        esac
                    }
                    guest_stderr() { echo fixture-error; }
                    pass() { echo "PASS $*"; }
                    fail() { echo "FAIL $*"; }
                    check_codex_self_update "$current"
                    test "$update_called" = 1
                ''', UPDATE_STATUS=str(update_status), VERSION_STATUS=str(version_status),
                    AFTER=after)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.startswith("PASS"), succeeds, result.stdout)

    def test_codex_config_preservation_checks_actual_contents(self):
        fragment = functions("seed_codex_update_config", "check_codex_config_preserved")
        fragment = fragment.replace("$HOME/", "$FIXTURE_HOME/")
        for mutation in ("unchanged", "changed", "deleted", "missing-snapshot"):
            with self.subTest(mutation=mutation), tempfile.TemporaryDirectory() as directory:
                result = shell(fragment + '''
                    set -eu
                    guest_exec() { "$@"; }
                    guest_stderr() { echo fixture-error; }
                    pass() { echo "PASS $*"; }
                    fail() { echo "FAIL $*"; }
                    seed_codex_update_config
                    case "$MUTATION" in
                        changed) echo '# changed' >> "$FIXTURE_HOME/.codex/config.toml" ;;
                        deleted) rm "$FIXTURE_HOME/.codex/config.toml" ;;
                        missing-snapshot) rm "$FIXTURE_HOME/.codex/coop-update-config.expected" ;;
                    esac
                    check_codex_config_preserved update
                ''', FIXTURE_HOME=directory, MUTATION=mutation)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.startswith("PASS"), mutation == "unchanged",
                                 result.stdout)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux guest provisioning")
    def test_fcnet_mask_replaces_existing_unit(self):
        setup = (Path(__file__).parent.parent / "scripts/guest/guest-config.sh").read_text()
        fragment = setup[:setup.index("echo '  [guest] Configuring guest networking...'")]
        with tempfile.TemporaryDirectory() as directory:
            unit = Path(directory) / "fcnet.service"
            unit.write_text("[Service]\nExecStart=/usr/local/bin/fcnet-setup.sh\n")
            fragment = fragment.replace("/etc/systemd/system/fcnet.service", str(unit))
            result = shell("systemctl() { return 1; }\n" + fragment)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(unit.is_symlink())
            self.assertEqual(os.readlink(unit), "/dev/null")

    def test_addresses(self):
        for addresses, expected in [
            ("2: eth0 inet 172.16.0.2/24\n2: eth0 inet 172.16.0.2/30", "172.16.0.2"),
            ("2: eth0 inet 172.16.0.3/24", "172.16.0.3"),
            ("", None),
            ("2: eth0 inet 172.16.0.2/24\n2: eth0 inet 172.16.0.3/24", None),
            ("2: eth0 inet 999.1.1.1/24", None),
            ("garbage", None),
        ]:
            with self.subTest(addresses=addresses):
                result = shell(functions("guest_ip_of") + '''
                    guest_exec() { printf '%s\n' "$FIXTURE"; }
                    guest_stderr() { echo transport-error; }
                    guest_ip_of example
                ''', FIXTURE=addresses)
                self.assertEqual(result.returncode == 0, expected is not None)
                if expected is not None:
                    self.assertEqual(result.stdout.strip(), expected)
        result = shell(functions("guest_ip_of") + '''
            guest_exec() { echo '2: eth0 inet 172.16.0.2/24'; return 255; }
            guest_stderr() { echo transport-error; }
            guest_ip_of example
        ''')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("transport-error", result.stderr)

    def test_ping_status_and_sudo(self):
        with tempfile.TemporaryDirectory() as directory:
            ping = Path(directory) / "ping"
            ping.write_text('#!/bin/sh\nexit "$PING_STATUS"\n')
            ping.chmod(0o755)
            for status, expected in [(0, 0), (1, 42), (2, 43), (127, 43)]:
                with self.subTest(status=status):
                    result = shell(functions("guest_ping") + '''
                        guest_exec() {
                            [[ "$1" == sudo && "$2" == -n ]] || return 99
                            shift 2
                            "$@" || return 1
                        }
                        guest_ping 172.16.0.3
                    ''', PATH=directory + ":" + os.environ["PATH"], PING_STATUS=str(status))
                    self.assertEqual(result.returncode, expected)

    def test_ping_transport_errors_and_unexpected_output(self):
        for status, output in [(1, ""), (255, ""), (0, "unexpected"),
                               (0, "no-reply\nextra"), (1, "no-reply")]:
            with self.subTest(status=status, output=output):
                result = shell(functions("guest_ping") + '''
                    guest_exec() { printf '%s\n' "$OUTPUT"; return "$STATUS"; }
                    guest_ping 172.16.0.3
                ''', STATUS=str(status), OUTPUT=output)
                self.assertEqual(result.returncode, 43)

    def test_only_ping_no_reply_counts_as_blocked(self):
        for status in (0, 1, 42, 43, 127, 255):
            with self.subTest(status=status):
                result = shell(functions("assert_guest_ping_blocked") + '''
                    guest_ping() { return "$PROBE_STATUS"; }
                    guest_stderr() { echo probe-error; }
                    pass() { echo PASS; }
                    fail() { echo "FAIL $*"; }
                    assert_guest_ping_blocked 172.16.0.3 blocked
                ''', PROBE_STATUS=str(status))
                self.assertEqual(result.stdout.startswith("PASS"), status == 42)
                if status not in (0, 42):
                    self.assertIn("probe-error", result.stdout)

    def test_http_retry_and_persistent_failures(self):
        for responses, expected, requests in [
            ([504, 200], "PASS HTTPS", 2),
            ([504], "FAIL HTTPS", 3),
            ([404], "FAIL HTTPS", 1),
        ]:
            with self.subTest(responses=responses), tempfile.TemporaryDirectory() as directory:
                seen = []

                class Handler(http.server.BaseHTTPRequestHandler):
                    def do_GET(self):
                        code = responses[min(len(seen), len(responses) - 1)]
                        seen.append(code)
                        self.send_response(code)
                        self.send_header("Content-Length", "0")
                        self.end_headers()

                    def log_message(self, *_args):
                        pass

                with http.server.HTTPServer(("127.0.0.1", 0), Handler) as server:
                    thread = threading.Thread(target=server.serve_forever)
                    thread.start()
                    try:
                        result = shell(functions("test_network") + '''
                            guest_exec() {
                                if [[ "$1" != curl ]]; then return 0; fi
                                local args=("$@")
                                args[${#args[@]}-1]="$TEST_URL"
                                "${args[@]}" 2>"$TEST_ERR"
                            }
                            guest_stderr() { cat "$TEST_ERR"; }
                            pass() { echo "PASS $*"; }
                            fail() { echo "FAIL $*"; }
                            test_network
                        ''', TEST_URL=f"http://127.0.0.1:{server.server_port}",
                            TEST_ERR=str(Path(directory) / "stderr"))
                    finally:
                        server.shutdown()
                        thread.join()
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(expected, result.stdout)
                self.assertEqual(len(seen), requests)
                if expected.startswith("FAIL"):
                    self.assertIn(f"HTTP {responses[-1]}", result.stdout)


if __name__ == "__main__":
    unittest.main()
