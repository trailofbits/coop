#!/usr/bin/env python3
"""Exercise release preflight dispatch and version gates without building VMs."""
import os
import re
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


class PreflightTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for directory in ('scripts', 'tests', 'bin'):
            (self.root / directory).mkdir()
        for name in ('awk', 'bash', 'dirname', 'grep', 'printenv', 'sed'):
            source = shutil.which(name)
            self.assertIsNotNone(source)
            (self.root / 'bin' / name).symlink_to(source)
        (self.root / 'bin/python3').symlink_to(sys.executable)
        (self.root / 'scripts/preflight-release.sh').write_text(
            (ROOT / 'scripts/preflight-release.sh').read_text())
        (self.root / 'Cargo.toml').write_text(
            '[workspace.package]\nversion = "9.8.7"\n'
            '[package]\nname = "coop"\nversion.workspace = true\n')
        self.lock()
        (self.root / 'CHANGELOG.md').write_text('## v9.8.7\n\nRelease notes.\n')
        self.log = self.root / 'calls'
        for name in ('cargo', 'cargo-deny', 'taplo', 'zizmor', 'cargo-kani'):
            self.executable('bin/' + name, '''#!/bin/bash
printf '%s %s\n' "${0##*/}" "$*" >> "$PREFLIGHT_CALLS"
if [[ "${0##*/} $*" == "cargo metadata --locked --format-version 1" && -n "${PREFLIGHT_REAL_CARGO:-}" ]]; then
  exec "$PREFLIGHT_REAL_CARGO" metadata --locked --format-version 1
fi
if [[ "${0##*/} $*" == "cargo build --release --workspace --target aarch64-unknown-linux-musl" ]]; then
  printf 'aarch64-musl-env %s %s\n' "${CC_aarch64_unknown_linux_musl:-}" "${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER:-}" >> "$PREFLIGHT_CALLS"
fi
if [[ "${0##*/} $*" == "cargo build --release --workspace --target x86_64-unknown-linux-musl" ]]; then
  printf 'x86_64-musl-env %s %s\n' "${CC_x86_64_unknown_linux_musl:-}" "${CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER:-}" >> "$PREFLIGHT_CALLS"
fi
if [[ "${0##*/} $*" == "${PREFLIGHT_FAIL:-}" ]]; then exit 1; fi
''')
        self.executable('bin/rustup', '#!/bin/bash\necho aarch64-unknown-linux-gnu\necho aarch64-unknown-linux-musl\n')
        self.executable('bin/aarch64-linux-musl-gcc', '#!/bin/bash\nexit 0\n')
        self.executable('bin/uname', '#!/bin/bash\necho Linux\n')
        self.executable('bin/git', '''#!/bin/bash
if [[ "$1" == rev-parse ]]; then exit 1; fi
''')
        for name in ('integration-install.sh', 'run-policy-integration.sh',
                     'integration-network.sh',
                     'integration-proxy-forward.sh'):
            self.executable('tests/' + name, '''#!/bin/bash
printf '%s\n' "${0##*/}" >> "$PREFLIGHT_CALLS"
if [[ "${0##*/}" == "${PREFLIGHT_FAIL:-}" ]]; then exit 1; fi
''')
        self.executable('tests/run-integration.sh', '''#!/bin/bash
printf 'run-integration.sh %s\n' "$*" >> "$PREFLIGHT_CALLS"
''')
        for name in ('test-integration-probes.py', 'test-preflight-release.py'):
            (self.root / 'tests' / name).write_text(
                'import os\nwith open(os.environ["PREFLIGHT_CALLS"], "a") as f:\n'
                f'    f.write("{name}\\n")\n')

    def executable(self, name, contents):
        path = self.root / name
        path.write_text(contents)
        path.chmod(0o755)

    def lock(self, proxy='9.8.7'):
        (self.root / 'Cargo.lock').write_text(
            '[[package]]\nname = "coop"\nversion = "9.8.7"\n'
            f'[[package]]\nname = "coop-proxy"\nversion = "{proxy}"\n')

    def run_preflight(self, fail='', quick=True, remote=None, extra_env=None, extra_args=()):
        args = ['bash', str(self.root / 'scripts/preflight-release.sh')]
        if quick:
            args.append('--quick')
        if remote:
            args.extend(['--remote', remote])
        args.extend(extra_args)
        env = {**os.environ, 'PATH': str(self.root / 'bin'),
               'PREFLIGHT_CALLS': str(self.log), 'PREFLIGHT_FAIL': fail}
        for name in ('CC_x86_64_unknown_linux_musl',
                     'CC_x86_64-unknown-linux-musl',
                     'CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER',
                     'CC_aarch64_unknown_linux_musl',
                     'CC_aarch64-unknown-linux-musl',
                     'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER'):
            env.pop(name, None)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            args,
            env=env,
            capture_output=True, text=True, timeout=20)

    def test_workspace_version_and_gates(self):
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Version sources agree; tag v9.8.7 is free.', result.stdout)
        calls = self.log.read_text().splitlines()
        for call in ('cargo clippy --workspace --all-targets --all-features -- -D warnings',
                     'cargo metadata --locked --format-version 1',
                     'cargo test --workspace', 'cargo deny --workspace check',
                     'cargo build --release --workspace --target aarch64-unknown-linux-musl',
                     'taplo format --check', 'test-integration-probes.py',
                     'test-preflight-release.py', 'integration-network.sh',
                     'integration-proxy-forward.sh', 'run-policy-integration.sh'):
            self.assertIn(call, calls)
        self.assertNotIn('Next: tag', result.stdout)
        self.assertIn('unrun gates before tagging', result.stdout)

    def test_stale_lockfile_fails_before_unlocked_cargo_and_stays_unchanged(self):
        real_cargo = subprocess.check_output(
            ['rustup', 'which', 'cargo'], text=True).strip()
        real_rustc = subprocess.check_output(
            ['rustup', 'which', 'rustc'], text=True).strip()
        (self.root / 'Cargo.toml').write_text(
            '[workspace]\nmembers = ["coop-proxy"]\n'
            '[workspace.package]\nversion = "9.8.7"\n'
            '[package]\nname = "coop"\nversion.workspace = true\n')
        (self.root / 'src').mkdir()
        (self.root / 'src/lib.rs').write_text('pub fn coop() {}\n')
        proxy = self.root / 'coop-proxy'
        (proxy / 'src').mkdir(parents=True)
        (proxy / 'Cargo.toml').write_text(
            '[package]\nname = "coop-proxy"\nversion.workspace = true\n')
        (proxy / 'src/lib.rs').write_text('pub fn proxy() {}\n')
        subprocess.run([real_cargo, 'generate-lockfile'], cwd=self.root,
                       check=True, capture_output=True, text=True)
        helper = self.root / 'helper'
        (helper / 'src').mkdir(parents=True)
        (helper / 'Cargo.toml').write_text(
            '[package]\nname = "helper"\nversion = "0.1.0"\n')
        (helper / 'src/lib.rs').write_text('pub fn helper() {}\n')
        with (self.root / 'Cargo.toml').open('a') as manifest:
            manifest.write('[dependencies]\nhelper = { path = "helper" }\n')
        original_lock = (self.root / 'Cargo.lock').read_bytes()

        result = self.run_preflight(extra_env={
            'PREFLIGHT_REAL_CARGO': real_cargo, 'RUSTC': real_rustc})

        self.assertNotEqual(result.returncode, 0)
        self.assertIn('FAIL: Cargo.lock consistency', result.stdout)
        self.assertIn('cannot update the lock file', result.stderr)
        self.assertEqual((self.root / 'Cargo.lock').read_bytes(), original_lock)
        self.assertEqual(self.log.read_text().splitlines(),
                         ['cargo metadata --locked --format-version 1'])

    def test_non_linux_namespace_gates_are_reported_as_unrun(self):
        self.executable('bin/uname', '#!/bin/bash\necho Darwin\n')
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Bridge isolation requires Linux', result.stdout)
        self.assertIn('Proxy reverse forwarding requires Linux', result.stdout)
        self.assertNotIn('integration-proxy-forward.sh', self.log.read_text().splitlines())
        self.assertNotIn('integration-network.sh', self.log.read_text().splitlines())
        self.assertNotIn('Next: tag', result.stdout)

    def test_release_notes_must_belong_to_the_selected_version(self):
        heading = '## v9.8.7\n'
        older = '## v9.8.6\nOlder notes.\n'
        for suffix in ('', older):
            with self.subTest(suffix=suffix):
                (self.root / 'CHANGELOG.md').write_text(heading + suffix)
                result = self.run_preflight()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('No release notes for v9.8.7', result.stdout)

        (self.root / 'CHANGELOG.md').write_text(heading + 'Fixes.\n' + older)
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_proxy_lock_mismatch_fails(self):
        self.lock(proxy='9.8.6')
        result = self.run_preflight()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Cargo.lock coop-proxy version (9.8.6)', result.stdout)

    def test_policy_integration_failure_is_fatal(self):
        result = self.run_preflight(fail='run-policy-integration.sh')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('FAIL: Integration — update/uninstall policies and release smoke',
                      result.stdout)

    def test_proxy_forward_failure_is_fatal(self):
        result = self.run_preflight(fail='integration-proxy-forward.sh')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('FAIL: Integration — proxy reverse forwarding', result.stdout)

    def test_workspace_test_failure_is_fatal(self):
        result = self.run_preflight(fail='cargo test --workspace')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('FAIL: Unit tests', result.stdout)

    def test_fuzz_reports_build_and_first_target_failure(self):
        self.executable('bin/cargo-fuzz', '#!/bin/bash\nexit 0\n')
        for stage in ('build', 'run parse_repo_slug -- -max_total_time=30'):
            with self.subTest(stage=stage):
                result = self.run_preflight(
                    fail='cargo +nightly fuzz ' + stage, extra_args=('--fuzz',),
                    extra_env={'FUZZ_SECONDS': '30'})
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('FAIL: Fuzzing', result.stdout)

    def test_installed_musl_target_without_cross_toolchain_fails_before_build(self):
        (self.root / 'bin/aarch64-linux-musl-gcc').unlink()
        result = self.run_preflight()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            'Install aarch64-linux-musl-gcc or set '
            'CC_aarch64_unknown_linux_musl', result.stdout)
        self.assertIn(
            'Install aarch64-linux-musl-gcc or set '
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER', result.stdout)
        self.assertNotIn(
            'cargo build --release --workspace --target '
            'aarch64-unknown-linux-musl', self.log.read_text().splitlines())

    def test_configured_musl_compiler_and_linker_are_used(self):
        (self.root / 'bin/aarch64-linux-musl-gcc').unlink()
        self.executable('bin/custom-musl-cc', '#!/bin/bash\nexit 0\n')
        result = self.run_preflight(extra_env={
            'CC_aarch64_unknown_linux_musl': 'custom-musl-cc',
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER': 'custom-musl-cc',
        })
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            'CC_aarch64_unknown_linux_musl=custom-musl-cc, '
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=custom-musl-cc',
            result.stdout)
        self.assertIn(
            'cargo build --release --workspace --target '
            'aarch64-unknown-linux-musl', self.log.read_text().splitlines())
        self.assertIn(
            'aarch64-musl-env custom-musl-cc custom-musl-cc',
            self.log.read_text().splitlines())

    def test_configured_missing_musl_tools_fail_before_build(self):
        result = self.run_preflight(extra_env={
            'CC_aarch64_unknown_linux_musl': 'missing-musl-cc',
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER':
                'missing-musl-linker',
        })
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            'CC_aarch64_unknown_linux_musl=missing-musl-cc does not name an '
            'executable on PATH', result.stdout)
        self.assertIn(
            'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER='
            'missing-musl-linker does not name an executable on PATH',
            result.stdout)
        self.assertNotIn(
            'cargo build --release --workspace --target '
            'aarch64-unknown-linux-musl', self.log.read_text().splitlines())

    def test_hyphenated_cc_override_takes_precedence(self):
        result = self.run_preflight(extra_env={
            'CC_aarch64-unknown-linux-musl': 'missing-priority-musl-cc',
            'CC_aarch64_unknown_linux_musl': 'aarch64-linux-musl-gcc',
        })
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            'CC_aarch64-unknown-linux-musl=missing-priority-musl-cc does not '
            'name an executable on PATH', result.stdout)
        self.assertNotIn(
            'cargo build --release --workspace --target '
            'aarch64-unknown-linux-musl', self.log.read_text().splitlines())

    def test_empty_hyphenated_cc_override_fails_before_build(self):
        result = self.run_preflight(extra_env={
            'CC_aarch64-unknown-linux-musl': '',
            'CC_aarch64_unknown_linux_musl': 'aarch64-linux-musl-gcc',
        })
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            'set CC_aarch64-unknown-linux-musl to an executable for that '
            'target', result.stdout)
        self.assertNotIn(
            'cargo build --release --workspace --target '
            'aarch64-unknown-linux-musl', self.log.read_text().splitlines())

    def test_native_linux_musl_gcc_is_auto_configured(self):
        self.executable(
            'bin/rustup',
            '#!/bin/bash\necho x86_64-unknown-linux-musl\n')
        self.executable('bin/musl-gcc', '#!/bin/bash\nexit 0\n')
        self.executable('bin/uname', '''#!/bin/bash
if [[ "$1" == -m ]]; then echo x86_64; else echo Linux; fi
''')
        result = self.run_preflight()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(
            'CC_x86_64_unknown_linux_musl=musl-gcc, '
            'CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc',
            result.stdout)
        self.assertIn(
            'cargo build --release --workspace --target '
            'x86_64-unknown-linux-musl', self.log.read_text().splitlines())
        self.assertIn(
            'x86_64-musl-env musl-gcc musl-gcc',
            self.log.read_text().splitlines())

    def test_native_arm64_linux_musl_gcc_is_auto_configured(self):
        (self.root / 'bin/aarch64-linux-musl-gcc').unlink()
        self.executable('bin/musl-gcc', '#!/bin/bash\nexit 0\n')
        for arch in ('aarch64', 'arm64'):
            with self.subTest(arch=arch):
                if self.log.exists():
                    self.log.unlink()
                self.executable('bin/uname', f'''#!/bin/bash
if [[ "$1" == -m ]]; then echo {arch}; else echo Linux; fi
''')
                result = self.run_preflight()
                self.assertEqual(
                    result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(
                    'CC_aarch64_unknown_linux_musl=musl-gcc, '
                    'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc',
                    result.stdout)
                self.assertIn(
                    'aarch64-musl-env musl-gcc musl-gcc',
                    self.log.read_text().splitlines())

    def test_cargo_config_names_both_musl_linkers(self):
        config = (ROOT / '.cargo/config.toml').read_text()
        self.assertIn('[target.x86_64-unknown-linux-musl]\n'
                      'linker = "x86_64-linux-musl-gcc"', config)
        self.assertIn('[target.aarch64-unknown-linux-musl]\n'
                      'linker = "aarch64-linux-musl-gcc"', config)

    def test_nonquick_runs_full_required_proxy_suite_on_both_platforms(self):
        result = self.run_preflight(quick=False, remote='tester@other')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        calls = self.log.read_text().splitlines()
        self.assertIn('run-integration.sh --full --require-proxy', calls)
        self.assertIn(
            'run-integration.sh --remote tester@other --full --require-proxy', calls)


class ReleaseBinaryTests(unittest.TestCase):
    def test_packaging_requires_release_identity_and_companion(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text()
        block = re.search(
            r"      - name: Verify release binaries\n.*?        run: \|\n(.*?)\n      - name:",
            workflow, re.S)[1]
        script = "\n".join(line[10:] for line in block.splitlines())
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary_dir = root / 'target/test-target/release'
            binary_dir.mkdir(parents=True)
            (root / 'bin').mkdir()
            git = root / 'bin/git'
            git.write_text('#!/bin/sh\necho abc1234\n')
            git.chmod(0o755)
            proxy = binary_dir / 'coop-proxy'
            proxy.write_text('#!/bin/sh\nexit 0\n')
            proxy.chmod(0o755)
            coop = binary_dir / 'coop'
            for version, companion, expected in [('coop 9.8.7 (abc1234)', True, 0),
                                                 ('coop 9.8.7-dev (abc1234+dirty)', True, 1),
                                                 ('coop 9.8.6 (abc1234)', True, 1),
                                                 ('coop 9.8.7 (abc1234)', False, 1)]:
                with self.subTest(version=version, companion=companion):
                    if not companion:
                        proxy.unlink()
                    coop.write_text(f"#!/bin/sh\nprintf '%s\\n' '{version}'\n")
                    coop.chmod(0o755)
                    result = subprocess.run(
                        ['bash', '-euc', script], cwd=root,
                        env={**os.environ, 'PATH': str(root / 'bin') + ':' + os.environ['PATH'],
                             'TAG': 'v9.8.7', 'TARGET': 'test-target'},
                        capture_output=True, text=True, timeout=10)
                    self.assertEqual(result.returncode, expected, result.stderr)


class RequiredProxyPhaseTests(unittest.TestCase):
    def test_seatbelt_selftest_prefers_current_source_profile(self):
        integration = (ROOT / 'tests/integration.sh').read_text()
        selection = ('seatbelt_profile_path() {'
                     + integration.split('seatbelt_profile_path() {', 1)[1]
                     .split('test_proxy() {', 1)[0])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts = root / 'tests'
            source = root / 'src' / 'seatbelt-proxy.sb'
            binary = root / 'target' / 'release' / 'coop'
            neighbor = binary.parent / 'seatbelt-proxy.sb'
            scripts.mkdir()
            source.parent.mkdir()
            (root / 'Cargo.toml').write_text('[package]\nname = "fixture"\n')
            neighbor.parent.mkdir(parents=True)
            source.write_text('current')
            neighbor.write_text('stale')
            result = subprocess.run(
                ['bash', '-c', selection + '\nseatbelt_profile_path "$1" "$2"',
                 'bash', str(scripts), str(binary)],
                capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(Path(result.stdout.strip()).resolve(), source.resolve())

            remote = root / 'remote'
            remote_source = remote / 'src' / 'src' / 'seatbelt-proxy.sb'
            remote_source.parent.mkdir(parents=True)
            (remote / 'src' / 'Cargo.toml').write_text('[package]\nname = "fixture"\n')
            remote_source.write_text('current remote')
            (remote / 'seatbelt-proxy.sb').write_text('stale remote')
            result = subprocess.run(
                ['bash', '-c', selection + '\nseatbelt_profile_path "$1" "$2"',
                 'bash', str(remote), str(remote / 'coop')],
                capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(Path(result.stdout.strip()).resolve(), remote_source.resolve())

    def test_missing_curl_or_proxy_is_failure_in_required_mode(self):
        integration = (ROOT / 'tests/integration.sh').read_text()
        proxy_function = ('test_proxy() {' + integration.split('test_proxy() {', 1)[1]
                          .split('# ── Interrupted setup test', 1)[0])
        for missing in ('curl', 'proxy'):
            with self.subTest(missing=missing), tempfile.TemporaryDirectory() as directory:
                script = proxy_function + '''
fail() { printf 'FAIL %s\\n' "$1"; fail_count=$((fail_count + 1)); }
skip() { printf 'SKIP %s\\n' "$1"; skip_count=$((skip_count + 1)); }
fail_count=0; skip_count=0
test_proxy
[[ "$fail_count" == 1 && "$skip_count" == 0 ]]
'''
                if missing == 'curl':
                    script = 'command() { return 1; }\n' + script
                result = subprocess.run(
                    ['bash', '-c', script],
                    env={**os.environ, 'BINARY': str(Path(directory) / 'coop'),
                         'COOP_TEST_REQUIRE_PROXY': '1'},
                    capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('FAIL credential-proxy prerequisites', result.stdout)


if __name__ == '__main__':
    unittest.main()
