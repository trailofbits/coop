#!/usr/bin/env python3
"""Exercise coop's root-owned disk repair with password-required sudo."""

import errno
import json
import os
import pathlib
import pty
import pwd
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import termios
import time


PASSWORD = b"unit-only"
SUDO_PROMPT = re.compile(rb"password(?:\s+for\s+[^:\r\n]*)?\s*:", re.IGNORECASE)


def process_snapshot(pid):
    def fields(process_id):
        try:
            lines = pathlib.Path(f"/proc/{process_id}/status").read_text().splitlines()
            values = dict(line.split(":", 1) for line in lines if ":" in line)
            state = {
                key: values.get(key, "").strip()
                for key in ("State", "Uid", "SigPnd", "SigBlk", "SigCgt")
            }
            state["wchan"] = pathlib.Path(f"/proc/{process_id}/wchan").read_text().strip()
            return state
        except FileNotFoundError:
            return {"State": "exited"}

    children_path = pathlib.Path(f"/proc/{pid}/task/{pid}/children")
    try:
        children = [int(value) for value in children_path.read_text().split()]
    except FileNotFoundError:
        children = []
    return {"coop": fields(pid), "children": [fields(child) for child in children]}


def run(*args, input_bytes=None):
    result = subprocess.run(
        args,
        input=input_bytes,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode:
        raise RuntimeError(f"fixture command failed: {args[0]}")


def invoke_coop(user, binary, config, cancel=False):
    pid, master = pty.fork()
    if pid == 0:
        os.chdir("/")
        os.initgroups(user.pw_name, user.pw_gid)
        os.setgid(user.pw_gid)
        os.setuid(user.pw_uid)
        environment = dict(
            HOME=user.pw_dir,
            USER=user.pw_name,
            LOGNAME=user.pw_name,
            LANG="C",
            LC_ALL="C",
            PATH="/usr/sbin:/usr/bin:/sbin:/bin",
        )
        os.execve(str(binary), [str(binary), "--config", str(config), "list"], environment)

    output = bytearray()
    prompted = False
    status = None
    started = time.monotonic()
    prompt_at = None
    deadline = started + 60
    try:
        while time.monotonic() < deadline:
            readable, _, _ = select.select([master], [], [], 0.1)
            if readable:
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    chunk = b""
                output.extend(chunk)
                if not prompted and SUDO_PROMPT.search(output):
                    prompt_at = time.monotonic()
                    deadline = prompt_at + (10 if cancel else 30)
                    if cancel:
                        # Signal coop alone so its bounded runner must stop sudo.
                        os.kill(pid, signal.SIGTERM)
                    else:
                        os.write(master, PASSWORD + b"\n")
                    prompted = True
            observed = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if observed is not None:
                status = observed
                break
        if status is not None:
            while select.select([master], [], [], 0.1)[0]:
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                output.extend(chunk)
        if status is None:
            elapsed = time.monotonic() - started
            after_prompt = None if prompt_at is None else time.monotonic() - prompt_at
            print(
                f"cancel timeout: elapsed={elapsed:.1f}s after_prompt={after_prompt} "
                f"output_bytes={len(output)} has_password_word={b'password' in output.lower()} "
                f"state={process_snapshot(pid)}",
                file=sys.stderr,
            )
            raise AssertionError("coop did not finish after the sudo prompt")
        if not prompted:
            raise AssertionError("disposable sudo policy did not request a password")
        if PASSWORD in output:
            raise AssertionError("sudo input was echoed to the terminal")
        if not termios.tcgetattr(master)[3] & termios.ECHO:
            raise AssertionError("terminal echo was not restored")
        success = status.si_code == os.CLD_EXITED and status.si_status == 0
        if cancel and success:
            raise AssertionError("cancelled coop command exited successfully")
        if not cancel and not success:
            raise AssertionError("coop failed after password entry")
    finally:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)
        os.close(master)


def invoke_coop_headless(user, binary, config):
    def drop_privileges():
        os.initgroups(user.pw_name, user.pw_gid)
        os.setgid(user.pw_gid)
        os.setuid(user.pw_uid)

    process = subprocess.Popen(
        [str(binary), "--config", str(config), "list"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd="/",
        start_new_session=True,
        preexec_fn=drop_privileges,
        env=dict(
            HOME=user.pw_dir,
            USER=user.pw_name,
            LOGNAME=user.pw_name,
            LANG="C",
            LC_ALL="C",
            PATH="/usr/sbin:/usr/bin:/sbin:/bin",
        ),
    )
    try:
        stdout, stderr = process.communicate(timeout=10)
    except subprocess.TimeoutExpired as error:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        # A descendant outside this group could still hold a pipe open. Close
        # our reads and bound the wait for the direct child as well.
        process.stdout.close()
        process.stderr.close()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
        raise AssertionError("headless sudo did not finish promptly") from error
    if b"Cannot repair managed storage" not in stderr or b"sudo" not in stderr.lower():
        raise AssertionError("headless repair did not report a sudo repair failure")
    if PASSWORD in stdout + stderr:
        raise AssertionError("headless sudo exposed the fixture password")


def compiled_test_executable(artifacts):
    for line in artifacts.read_text().splitlines():
        record = json.loads(line)
        if (
            record.get("reason") == "compiler-artifact"
            and record.get("target", {}).get("name") == "coop"
            and "lib" in record.get("target", {}).get("kind", [])
            and record.get("profile", {}).get("test")
            and record.get("executable")
        ):
            return pathlib.Path(record["executable"])
    raise AssertionError("Cargo did not report the coop library test executable")


def invoke_root_work_cancellation(user, executable, scratch):
    marker = scratch / "root-command-pid"
    pid, master = pty.fork()
    if pid == 0:
        os.chdir("/")
        os.initgroups(user.pw_name, user.pw_gid)
        os.setgid(user.pw_gid)
        os.setuid(user.pw_uid)
        environment = dict(
            HOME=user.pw_dir,
            USER=user.pw_name,
            LOGNAME=user.pw_name,
            LANG="C",
            LC_ALL="C",
            PATH="/usr/sbin:/usr/bin:/sbin:/bin",
            COOP_SUDO_ROOT_MARKER=str(marker),
        )
        os.execve(
            str(executable),
            [
                str(executable),
                "--exact",
                "process_output::tests::foreground_sudo_cancellation_after_root_command_starts",
                "--ignored",
                "--nocapture",
            ],
            environment,
        )

    output = bytearray()
    prompted = False
    root_pidfd = None
    status = None
    deadline = time.monotonic() + 45
    try:
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                try:
                    output.extend(os.read(master, 8192))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
            if not prompted and SUDO_PROMPT.search(output):
                os.write(master, PASSWORD + b"\n")
                prompted = True
            if prompted and root_pidfd is None and marker.exists():
                root_pidfd = os.pidfd_open(int(marker.read_text()))
                if select.select([root_pidfd], [], [], 0)[0]:
                    raise AssertionError("root command exited before cancellation")
                # Signal coop alone, after the root command is demonstrably live.
                os.kill(pid, signal.SIGTERM)
            observed = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if observed is not None:
                status = observed
                break
        if status is None:
            raise AssertionError("coop test did not finish after cancelling root work")
        while select.select([master], [], [], 0.1)[0]:
            try:
                output.extend(os.read(master, 8192))
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
        if not prompted or root_pidfd is None:
            raise AssertionError("sudo prompt or root command was not reached")
        if not select.select([root_pidfd], [], [], 0)[0]:
            raise AssertionError("root command survived coop cancellation")
        if PASSWORD in output:
            raise AssertionError("sudo input was echoed during root work")
        if not termios.tcgetattr(master)[3] & termios.ECHO:
            raise AssertionError("terminal echo was not restored after root work")
        if status.si_code != os.CLD_EXITED or status.si_status != 0:
            raise AssertionError("coop did not report an interrupted root command")
    finally:
        try:
            os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        if root_pidfd is not None:
            if not select.select([root_pidfd], [], [], 0)[0]:
                try:
                    signal.pidfd_send_signal(root_pidfd, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            os.close(root_pidfd)
        os.waitpid(pid, 0)
        os.close(master)


def main(binary, artifacts):
    if os.geteuid() != 0:
        raise RuntimeError("integration-sudo-prompt.py requires root")

    name = f"coopci{os.getpid()}"
    scratch = pathlib.Path(tempfile.mkdtemp(prefix="coop-ci-sudo-"))
    created_user = False
    try:
        run("useradd", "-m", "-s", "/bin/sh", name)
        created_user = True
        run("chpasswd", input_bytes=name.encode() + b":" + PASSWORD + b"\n")
        run("usermod", "-aG", "sudo", name)
        user = pwd.getpwnam(name)

        scratch.chmod(0o755)
        staged_binary = scratch / "coop"
        shutil.copyfile(binary, staged_binary)
        staged_binary.chmod(0o755)
        staged_test = scratch / "coop-test"
        shutil.copyfile(compiled_test_executable(artifacts), staged_test)
        staged_test.chmod(0o755)
        data = scratch / "data"
        image = data / "images" / "default"
        image.mkdir(parents=True)
        for directory in (data, data / "images", image):
            directory.chmod(0o700)
            os.chown(directory, user.pw_uid, user.pw_gid)
        disk = image / "rootfs-template.ext4.new"
        disk.write_bytes(b"disk fixture")
        disk.chmod(0o666)
        config = scratch / "config.toml"
        config.write_text(f'data_dir = "{data}"\n[updates]\nmode = "off"\n')
        config.chmod(0o644)

        invoke_coop_headless(user, staged_binary, config)
        if disk.stat().st_mode & 0o777 != 0o666:
            raise AssertionError("headless repair changed disk mode")
        invoke_coop(user, staged_binary, config, cancel=True)
        if disk.stat().st_mode & 0o777 != 0o666:
            raise AssertionError("cancelled repair changed disk mode")
        invoke_coop(user, staged_binary, config)
        if disk.stat().st_mode & 0o777 != 0o600:
            raise AssertionError("root-owned disk was not sealed")
        invoke_root_work_cancellation(user, staged_test, scratch)
        print("headless, password-required repair, and root-work cancellation: passed")
    finally:
        try:
            if created_user:
                run("userdel", "-r", name)
        finally:
            shutil.rmtree(scratch)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: integration-sudo-prompt.py <coop-binary> <cargo-test-artifacts>")
    main(pathlib.Path(sys.argv[1]).resolve(), pathlib.Path(sys.argv[2]).resolve())
