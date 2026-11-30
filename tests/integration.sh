#!/usr/bin/env bash
set -euo pipefail

# Integration tests for coop VM lifecycle.
#
# This script runs locally on the machine where the coop binary lives.
# For remote (cross-compile + deploy) usage, see tests/run-integration.sh.
#
# Usage:
#   ./tests/integration.sh --binary /path/to/coop [options]
#
# Options:
#   --binary PATH    Path to pre-built binary (required)
#   --profile LIST   Comma-separated profiles to install (default: python,node)
#   --name NAME      Instance name prefix (default: test-<pid>)
#   --full           Run extended tests (workspace sync, multi-instance)
#   --shard NAME     Run all (default), lifecycle, workspace, config, features, or selective phases.
#                    Named shards require --full and separate disposable hosts.
#
# Environment defaults (flags take precedence):
#   TEST_BINARY            — Path to pre-built binary
#   TEST_PROFILES          — Comma-separated profiles to install
#   TEST_INSTANCE          — Instance name prefix
#   TEST_FULL              — Set to 1 for extended tests
#   COOP_TEST_DESTRUCTIVE  — Set to 1 to run the `coop destroy --all` phase.
#                            Off by default because it wipes every coop-managed
#                            instance on the host, including ones not owned by
#                            this test run. Enable only on clean/CI hosts.

# ── Defaults ──────────────────────────────────────────────────

BINARY="${TEST_BINARY:-}"
PROFILES="${TEST_PROFILES:-python,node}"
INSTANCE="${TEST_INSTANCE:-test-$$}"
FULL="${TEST_FULL:-0}"
SHARD=all
SUITE_CONFIG=""

# Track all instances we create for cleanup
STARTED_INSTANCES=()

# ── Argument parsing ─────────────────────────────────────────

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)  BINARY="$2";  shift 2 ;;
        --profile) PROFILES="$2"; shift 2 ;;
        --name)    INSTANCE="$2"; shift 2 ;;
        --full)    FULL=1;        shift ;;
        --shard)
            [[ $# -ge 2 ]] || { echo "--shard requires a name" >&2; exit 1; }
            SHARD="$2"
            shift 2
            ;;
        --help|-h)
            sed -n '/^# Usage:/,/^$/{
                /^$/q
                s/^# \{0,1\}//p
            }' "$0"
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

case "$SHARD" in
    all) ;;
    lifecycle|workspace|config|features|selective)
        [[ "$FULL" == 1 ]] || { echo "--shard requires --full" >&2; exit 1; }
        ;;
    *) echo "Unknown shard: $SHARD" >&2; exit 1 ;;
esac

if [[ "${COOP_TEST_REQUIRE_PROXY:-0}" == 1 && "$SHARD" != all && "$SHARD" != config ]]; then
    echo "--require-proxy requires the all or config shard" >&2
    exit 1
fi

if [[ -z "$BINARY" ]]; then
    echo "ERROR: --binary is required" >&2
    echo "  Usage: $0 --binary /path/to/coop [options]" >&2
    echo "  Or use tests/run-integration.sh which builds automatically." >&2
    exit 1
fi

# Detach from the controlling terminal's stdin. coop gates interactive prompts
# on stdin being a TTY. Under CI stdin is already not a TTY, but when the suite runs from an interactive shell (the release
# preflight) those prompts would read real keystrokes and block. Redirecting the
# whole script makes every coop subprocess see a non-TTY stdin regardless of how
# the suite is invoked. The script itself never reads stdin.
exec </dev/null

# ── Output helpers ────────────────────────────────────────────

pass_count=0
fail_count=0
skip_count=0
SKIPPED=()
proxy_phase_ran=0
suite_summary_complete=0

pass() {
    pass_count=$((pass_count + 1))
    echo "  PASS  $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "  FAIL  $1"
    if [[ -n "${2:-}" ]]; then
        echo "        $2"
    fi
}

skip() {
    skip_count=$((skip_count + 1))
    SKIPPED+=("$1${2:+ ($2)}")
    echo "  SKIP  $1${2:+ ($2)}"
}

summary() {
    echo ""
    echo "────────────────────────────────────────"
    echo "  $pass_count passed, $fail_count failed, $skip_count skipped"
    echo "────────────────────────────────────────"
    if [[ $skip_count -gt 0 ]]; then
        printf '  Skipped phases/checks:\n'
        printf '    - %s\n' "${SKIPPED[@]}"
    fi
    suite_summary_complete=1
    if [[ $fail_count -gt 0 ]]; then
        exit 1
    fi
}

# ── Execution wrapper ─────────────────────────────────────────

# Run the coop binary. Returns exit code, captures stdout+stderr.
# Usage: coop <subcommand> [args...]
# Output goes to $HARNESS_OUT (stdout) and $HARNESS_ERR (stderr).
HARNESS_OUT=""
HARNESS_ERR=""

coop() {
    local rc=0
    local args=("$@")
    if [[ -n "${SUITE_CONFIG:-}" ]]; then
        local has_config=0
        local a
        for a in "${args[@]}"; do
            if [[ "$a" == "--config" || "$a" == --config=* ]]; then
                has_config=1
                break
            fi
        done
        if [[ "$has_config" -eq 0 ]]; then
            args=(--config "$SUITE_CONFIG" "${args[@]}")
        fi
    fi
    HARNESS_OUT=$("$BINARY" "${args[@]}" 2>"$tmpdir/stderr") || rc=$?
    HARNESS_ERR=$(cat "$tmpdir/stderr")
    return $rc
}

# Run a command expecting failure. Returns 0 if the command fails.
coop_fails() {
    if coop "$@"; then
        return 1
    else
        return 0
    fi
}

# Run a command in the guest VM via `coop shell -- <cmd>`.
# RUST_LOG=off suppresses tracing output that would mix with command output.
# Stderr is captured in $tmpdir/guest_stderr for diagnostics on failure.
guest_exec() {
    local inst="${GUEST_INSTANCE:-$INSTANCE}"
    RUST_LOG=off "$BINARY" shell "$inst" -- "$@" 2>"$tmpdir/guest_stderr"
}

# Run the exec subcommand (captures stdout, propagates exit code).
coop_exec() {
    local inst="${GUEST_INSTANCE:-$INSTANCE}"
    RUST_LOG=off "$BINARY" exec "$inst" -- "$@" 2>"$tmpdir/guest_stderr"
}

# Return captured stderr from the last guest_exec/coop_exec call.
guest_stderr() {
    cat "$tmpdir/guest_stderr" 2>/dev/null
}

lima_display() {
    limactl list --json | python3 -c '
import json
import sys

target = sys.argv[1]
for line in sys.stdin:
    entry = json.loads(line)
    if entry.get("name") == target:
        print(entry.get("config", {}).get("video", {}).get("display", ""))
        raise SystemExit(0)
raise SystemExit(1)
' "coop-$INSTANCE"
}

# Assert the effective Lima configuration stays headless. This is intentionally
# end-to-end: it catches create or restart paths that bypass coop's shared
# headless launcher or persist a graphical display in lima.yaml.
assert_lima_headless() {
    local phase="$1" display=""
    if [[ "$(uname -s)" != "Darwin" ]]; then
        return
    fi
    if display=$(lima_display) && [[ "$display" == "none" ]]; then
        pass "Lima stays headless $phase"
    else
        fail "Lima stays headless $phase" "video.display=${display:-missing}"
    fi
}

# Stopped instances omit disk size from status; inspect the host image instead.
host_disk_bytes() {
    local inst="$1"
    if [[ $(uname -s) == Darwin ]]; then
        local dir="${LIMA_HOME:-$HOME/.lima}/coop-$inst"
        local disk="$dir/disk"
        [[ -e "$disk" ]] || disk="$dir/diffdisk"
        stat -L -f %z "$disk"
    else
        stat -c %s "$HOME/.coop/instances/$inst/rootfs.ext4"
    fi
}

# Read ext4's reported capacity only while the Firecracker guest is stopped.
host_ext4_bytes() {
    local inst="$1"
    sudo -n dumpe2fs -h "$HOME/.coop/instances/$inst/rootfs.ext4" 2>/dev/null |
        awk '/^Block count:/ { count = $3 } /^Block size:/ { size = $3 } END { if (!count || !size) exit 1; printf "%.0f", count * size }'
}

# Cross-platform timeout wrapper. Prefer GNU timeout (Linux, or macOS with
# coreutils installed as `gtimeout`); fall back to a perl-based implementation
# since perl ships in the macOS base system.
if command -v timeout >/dev/null 2>&1; then
    _timeout() { timeout "$@"; }
elif command -v gtimeout >/dev/null 2>&1; then
    _timeout() { gtimeout "$@"; }
else
    _timeout() {
        perl -e '
            my $d = shift;
            my $pid = fork() // die "fork: $!";
            if ($pid == 0) { exec @ARGV; die "exec: $!"; }
            local $SIG{ALRM} = sub {
                kill TERM => $pid;
                sleep 1;
                kill KILL => $pid;
                waitpid $pid, 0;
                exit 124;
            };
            alarm $d;
            waitpid $pid, 0;
            alarm 0;
            exit($? & 127 ? 128 + ($? & 127) : $? >> 8);
        ' "$@"
    }
fi

# Remove an instance from the tracked list.
untrack_instance() {
    local target="$1"
    local new_list=()
    for inst in "${STARTED_INSTANCES[@]+"${STARTED_INSTANCES[@]}"}"; do
        if [[ "$inst" != "$target" ]]; then
            new_list+=("$inst")
        fi
    done
    STARTED_INSTANCES=("${new_list[@]+"${new_list[@]}"}")
}

# ── Verify binary ─────────────────────────────────────────────

verify_binary() {
    echo "Using binary: $BINARY"
    if [[ ! -x "$BINARY" ]]; then
        echo "ERROR: binary not found or not executable: $BINARY" >&2
        exit 1
    fi
}

# ── Cleanup trap ──────────────────────────────────────────────

cleanup() {
    local exit_status=$?
    echo ""
    echo "Cleaning up..."

    for inst in "${STARTED_INSTANCES[@]+"${STARTED_INSTANCES[@]}"}"; do
        echo "Destroying instance '$inst'..."
        coop destroy "$inst" 2>/dev/null || true
    done

    if [[ -d "${tmpdir:-}" ]]; then
        rm -rf "$tmpdir"
    fi

    if [[ -d "${ws_tmpdir:-}" ]]; then
        rm -rf "$ws_tmpdir"
    fi

    if [[ "$suite_summary_complete" != 1 && "$exit_status" -eq 0 ]]; then
        echo "ERROR: integration suite exited before its summary" >&2
        exit 1
    fi
}

trap cleanup EXIT

# ── Test phases ───────────────────────────────────────────────

# ── Pre-VM tests ──────────────────────────────────────────────

test_validate() {
    echo ""
    echo "=== Phase: validate ==="

    if coop validate; then
        pass "validate exits 0"
    else
        fail "validate exits 0" "exit code: $?"
    fi

    if echo "$HARNESS_OUT" | grep -qi "OK"; then
        pass "validate reports OK"
    else
        fail "validate reports OK" "got: $HARNESS_OUT"
    fi

    # `[codex] auth = "chatgpt"` uses ChatGPT workspace credentials while the
    # OpenAI proxy injects an API key, so the pair is rejected at parse time.
    local conflict_dir conflict_cfg
    conflict_dir=$(mktemp -d)
    conflict_cfg="$conflict_dir/config.toml"
    cat >"$conflict_cfg" <<'CONFLICTEOF'
[codex]
auth = "chatgpt"

[proxy.openai]
credential = "cmd:echo sk-test"
auth = "bearer"
CONFLICTEOF

    if coop_fails --config "$conflict_cfg" validate; then
        if grep -q "conflicts with \[proxy.openai\]" <<<"$HARNESS_ERR$HARNESS_OUT"; then
            pass "validate rejects codex.auth=chatgpt with [proxy.openai]"
        else
            fail "validate rejects codex.auth=chatgpt with [proxy.openai]" \
                "wrong error: $HARNESS_ERR$HARNESS_OUT"
        fi
    else
        fail "validate rejects codex.auth=chatgpt with [proxy.openai]" \
            "validate unexpectedly succeeded"
    fi

    rm -rf "$conflict_dir"
}

test_completions() {
    echo ""
    echo "=== Phase: shell completions ==="

    # Dynamic script generation must succeed for each supported shell.
    for shell in bash zsh fish powershell elvish; do
        if coop completions "$shell" >/dev/null; then
            pass "completions $shell exits 0"
        else
            fail "completions $shell exits 0" "exit code: $?"
        fi
    done

    local dyn_out
    if dyn_out=$(bash --noprofile --norc -c '
        completion_binary=$1
        source /dev/stdin <<<"$("$completion_binary" completions bash)"
        coop() { "$completion_binary" "$@"; }
        COMP_WORDS=(coop "")
        COMP_CWORD=1
        COMP_TYPE=9
        _clap_complete_coop coop ""
        printf "%s\n" "${COMPREPLY[@]}"
    ' bash "$BINARY" 2>&1); then
        for sub in shell claude destroy network completions; do
            if grep -Fxq "$sub" <<<"$dyn_out"; then
                pass "generated bash completion offers \`$sub\`"
            else
                fail "generated bash completion offers \`$sub\`" "got: $dyn_out"
            fi
        done
    else
        fail "generated bash completion request exits 0" "exit code: $?, output: $dyn_out"
    fi

    # Dynamic completion: the engine must return a usable subcommand list
    # when called via the CompleteEnv protocol.
    if dyn_out=$(_CLAP_COMPLETE_INDEX=1 _CLAP_IFS=$'\013' \
                 COMPLETE=bash "$BINARY" -- coop "" 2>&1); then
        for sub in shell claude destroy network completions; do
            if echo "$dyn_out" | tr $'\013' '\n' | grep -qx "$sub"; then
                pass "dynamic completion offers \`$sub\`"
            else
                fail "dynamic completion offers \`$sub\`" \
                    "got: $(echo "$dyn_out" | tr $'\013' '\n')"
            fi
        done
    else
        fail "dynamic completion request exits 0" "exit code: $?, output: $dyn_out"
    fi
}

test_running_vm_completions() {
    echo ""
    echo "=== Phase: running VM completions ==="

    local candidates
    if candidates=$(_CLAP_COMPLETE_INDEX=2 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop shell "" 2>&1); then
        if tr $'\013' '\n' <<<"$candidates" | grep -Fxq "$INSTANCE"; then
            pass "shell completion offers running instance"
        else
            fail "shell completion offers running instance" "got: $candidates"
        fi
    else
        fail "shell completion exits 0" "exit code: $?, output: $candidates"
    fi

    if candidates=$(_CLAP_COMPLETE_INDEX=2 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop start "" 2>&1); then
        if tr $'\013' '\n' <<<"$candidates" | grep -Fxq "$INSTANCE"; then
            fail "start completion excludes running instance" "got: $candidates"
        else
            pass "start completion excludes running instance"
        fi
    else
        fail "start completion exits 0" "exit code: $?, output: $candidates"
    fi

    if candidates=$(_CLAP_COMPLETE_INDEX=2 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop network "" 2>&1); then
        if tr $'\013' '\n' <<<"$candidates" | grep -Fxq "$INSTANCE"; then
            pass "network completion offers instance"
        else
            fail "network completion offers instance" "got: $candidates"
        fi
    else
        fail "network instance completion exits 0" "exit code: $?, output: $candidates"
    fi

    if candidates=$(_CLAP_COMPLETE_INDEX=3 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop network "$INSTANCE" "" 2>&1); then
        local completed
        completed=$(tr $'\013' '\n' <<<"$candidates")
        if grep -Fxq "open" <<<"$completed" && grep -Fxq "isolated" <<<"$completed"; then
            pass "network mode completion offers the closed enum"
        else
            fail "network mode completion offers the closed enum" "got: $completed"
        fi
    else
        fail "network mode completion exits 0" "exit code: $?, output: $candidates"
    fi
}

test_stopped_vm_completions() {
    echo ""
    echo "=== Phase: stopped VM completions ==="

    local candidates
    if candidates=$(_CLAP_COMPLETE_INDEX=2 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop start "" 2>&1); then
        if tr $'\013' '\n' <<<"$candidates" | grep -Fxq "$INSTANCE"; then
            pass "start completion offers stopped instance"
        else
            fail "start completion offers stopped instance" "got: $candidates"
        fi
    else
        fail "start completion exits 0 for stopped instance" "exit code: $?, output: $candidates"
    fi

    if candidates=$(_CLAP_COMPLETE_INDEX=2 _CLAP_IFS=$'\013' \
                    COMPLETE=bash "$BINARY" -- coop shell "" 2>&1); then
        if tr $'\013' '\n' <<<"$candidates" | grep -Fxq "$INSTANCE"; then
            fail "shell completion excludes stopped instance" "got: $candidates"
        else
            pass "shell completion excludes stopped instance"
        fi
    else
        fail "shell completion exits 0 for stopped instance" "exit code: $?, output: $candidates"
    fi
}

test_invalid_names() {
    echo ""
    echo "=== Phase: invalid instance names ==="

    # Path traversal
    if coop_fails start "../../../tmp/evil" --no-agents; then
        pass "rejects path traversal name"
    else
        fail "rejects path traversal name" "should have failed"
    fi

    # Newline injection
    if coop_fails start $'evil\nname' --no-agents; then
        pass "rejects newline in name"
    else
        fail "rejects newline in name" "should have failed"
    fi

    # Empty name is fine (auto-generated), but spaces are not
    if coop_fails start "name with spaces" --no-agents; then
        pass "rejects spaces in name"
    else
        fail "rejects spaces in name" "should have failed"
    fi

    local invalid_name
    for invalid_name in _vm test_vm vm-_one vm_-one vm--one vm-; do
        if coop_fails start "$invalid_name" --no-agents \
            && [[ "$HARNESS_ERR" == *"Instance name"* ]]; then
            pass "rejects nonportable name ($invalid_name)"
        else
            fail "rejects nonportable name ($invalid_name)" \
                "expected an instance-name validation error"
        fi
    done
}

# ── Guest-memory floor (issue #404) ───────────────────────────
#
# A below-floor `--mem` must be rejected at the CLI boundary
# (`VmMemory::parse_cli`), before any VM is created — so these are fast
# negative checks that never boot. This is the headline #404 regression:
# `coop up --mem 16` previously created an unbootable VM instead of failing.
test_mem_floor() {
    echo ""
    echo "=== Phase: guest-memory floor rejection ==="

    if coop_fails up --mem 16 --no-agents "$tmpdir"; then
        pass "up rejects --mem below the 128 MiB floor"
    else
        fail "up rejects --mem below the 128 MiB floor" "should have failed fast"
    fi

    if coop_fails setup --mem 16 --yes; then
        pass "setup rejects --mem below the 128 MiB floor"
    else
        fail "setup rejects --mem below the 128 MiB floor" "should have failed fast"
    fi

    # config.toml vector: a below-floor mem_size_mib is rejected at load.
    local bad_cfg="$tmpdir/mem-floor-config.toml"
    printf '[vm]\nmem_size_mib = 16\n' >"$bad_cfg"
    if "$BINARY" --config "$bad_cfg" validate 2>"$tmpdir/mem_floor_cfg_stderr"; then
        fail "config.toml rejects mem_size_mib below the floor" "load should have failed"
    elif grep -q "is too low" "$tmpdir/mem_floor_cfg_stderr"; then
        pass "config.toml rejects mem_size_mib below the floor"
    else
        fail "config.toml rejects mem_size_mib below the floor" \
            "failed for the wrong reason: $(cat "$tmpdir/mem_floor_cfg_stderr")"
    fi

    # A valid boundary value reaches profile resolution before any VM work.
    if coop_fails up --mem 128 --profile invalid-profile "$tmpdir"; then
        if grep -q "Unknown profile" <<<"$HARNESS_ERR"; then
            pass "up accepts --mem at the 128 MiB boundary"
        else
            fail "up accepts --mem at the 128 MiB boundary" \
                "failed before profile resolution: $HARNESS_ERR"
        fi
    else
        fail "up accepts --mem at the 128 MiB boundary" \
            "unexpectedly accepted invalid profile"
    fi
}

# ── Profiles list/show ────────────────────────────────────────

test_profiles_cli() {
    echo ""
    echo "=== Phase: profiles list/show ==="

    # `profiles list` exits 0 and includes builtin names
    if coop profiles list; then
        pass "profiles list exits 0"
    else
        fail "profiles list exits 0" "exit code: $?"
    fi

    for name in python node c fuzz rust go; do
        if echo "$HARNESS_OUT" | grep -q "$name"; then
            pass "profiles list includes $name"
        else
            fail "profiles list includes $name" "output: $HARNESS_OUT"
        fi
    done

    # Bare `profiles` defaults to list
    if coop profiles; then
        pass "bare profiles exits 0"
    else
        fail "bare profiles exits 0" "exit code: $?"
    fi

    if echo "$HARNESS_OUT" | grep -q "Builtin:"; then
        pass "bare profiles shows Builtin header"
    else
        fail "bare profiles shows Builtin header" "output: $HARNESS_OUT"
    fi

    # `profiles show <name>` exits 0 and prints profile details
    if coop profiles show rust; then
        pass "profiles show rust exits 0"
    else
        fail "profiles show rust exits 0" "exit code: $?"
    fi

    if echo "$HARNESS_OUT" | grep -q "Profile: rust (builtin)"; then
        pass "profiles show rust reports builtin origin"
    else
        fail "profiles show rust reports builtin origin" "output: $HARNESS_OUT"
    fi

    for field in apt_packages pre_install post_install marketplaces plugins; do
        if echo "$HARNESS_OUT" | grep -q "$field"; then
            pass "profiles show rust includes $field"
        else
            fail "profiles show rust includes $field" "output: $HARNESS_OUT"
        fi
    done

    # `profiles show <unknown>` fails
    if coop_fails profiles show nonexistent-profile; then
        pass "profiles show rejects unknown profile"
    else
        fail "profiles show rejects unknown profile" "should have failed"
    fi
}

# ── Setup ─────────────────────────────────────────────────────

test_private_storage() {
    echo ""
    echo "=== Phase: private host storage ==="
    local result
    if result=$(python3 - "$INSTANCE" <<'PYMODE'
import os
import pathlib
import stat
import sys

root = pathlib.Path.home() / ".coop"
instance = root / "instances" / sys.argv[1]
for directory in (root, root / "images", root / "instances", root / "state", instance):
    assert stat.S_IMODE(directory.stat().st_mode) == 0o700, directory
state = instance / "instance.json"
assert state.is_file(), state
assert stat.S_IMODE(state.stat().st_mode) == 0o600, state
for state in instance.glob("*.json"):
    assert stat.S_IMODE(state.stat().st_mode) == 0o600, state
boot_state = instance / "agent-boot-state"
if boot_state.exists():
    assert stat.S_IMODE(boot_state.stat().st_mode) == 0o600, boot_state
if sys.platform == "darwin":
    directory = pathlib.Path(os.environ.get("LIMA_HOME", str(pathlib.Path.home() / ".lima"))) / ("coop-" + sys.argv[1])
    assert stat.S_IMODE(directory.stat().st_mode) == 0o700, directory
    disk = next((directory / name for name in ("disk", "diffdisk") if (directory / name).exists()), None)
else:
    config = instance / "vm_config.json"
    assert config.is_file(), config
    assert stat.S_IMODE(config.stat().st_mode) == 0o600, config
    disk = instance / "rootfs.ext4"
assert disk is not None and disk.is_file(), disk
assert stat.S_IMODE(disk.stat().st_mode) == 0o600, disk
images = list((root / "images").glob("*/*.ext4")) + list((root / "images").glob("*/*.img"))
assert images, "no template disk found"
for image in images:
    assert stat.S_IMODE(image.parent.stat().st_mode) == 0o700, image.parent
    assert stat.S_IMODE(image.stat().st_mode) == 0o600, image
PYMODE
    ); then
        pass "managed directories, state, and VM disks have private modes"
    else
        fail "managed directories, state, and VM disks have private modes" "$result"
    fi
}

test_setup() {
    echo ""
    echo "=== Phase: setup ==="

    local args=(setup -y)
    # The full suite exercises `agent update --agent codex`; force the initial image
    # build so that test cannot silently reuse a pre-fix local template.
    if [[ "$FULL" == "1" ]]; then
        args+=(--rebuild)
    fi
    if [[ -n "$PROFILES" ]]; then
        args+=(--profile "$PROFILES")
    fi

    if coop "${args[@]}"; then
        pass "setup exits 0"
    else
        fail "setup exits 0" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        echo "FATAL: setup failed, cannot continue"
        exit 1
    fi

    if [[ "$(uname -s)" == Linux ]]; then
        if python3 - <<'PYPAIR'
import hashlib
import os
import pathlib
import stat

root = pathlib.Path('/var/lib/coop/firecracker/v1.18.0')
expected = {
    'x86_64': (
        'b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba',
        'ddadbaa15b5c942271a83b7040ca7259c8ccf92a9e08d44cce0b86fa407ba460',
    ),
    'aarch64': (
        '6f9e08df0a0072e3e7086c51ff434c034d705845e349175a01beb3f9cc025ce3',
        '7ea8f46abdc6f1d1a0b58ce89ce6ca38be8a292a43d7e61cf88275318263c540',
    ),
}[os.uname().machine]
for path in [pathlib.Path('/var/lib/coop'), root.parent, root]:
    info = path.lstat()
    assert stat.S_ISDIR(info.st_mode) and info.st_uid == 0, path
    assert stat.S_IMODE(info.st_mode) & 0o022 == 0, path
for name, digest in zip(('firecracker', 'jailer'), expected):
    path = root / name
    info = path.lstat()
    assert stat.S_ISREG(info.st_mode) and info.st_uid == 0, path
    assert stat.S_IMODE(info.st_mode) & 0o111 != 0, path
    assert stat.S_IMODE(info.st_mode) & 0o022 == 0, path
    assert hashlib.sha256(path.read_bytes()).hexdigest() == digest, path
PYPAIR
        then
            pass "managed Firecracker and jailer are a root-owned matching pair"
        else
            fail "managed Firecracker and jailer are a root-owned matching pair"
        fi

        local custom_vmm_cfg="$tmpdir/custom-vmm-config.toml"
        printf 'firecracker_bin = "/bin/false"\n' > "$custom_vmm_cfg"
        if coop --config "$custom_vmm_cfg" setup -y; then
            fail "custom Firecracker binary fails setup preflight" "setup unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"Custom firecracker_bin"* ]]; then
            pass "custom Firecracker binary fails setup preflight"
        else
            fail "custom Firecracker binary fails setup preflight" "$HARNESS_ERR"
        fi

        if coop --config "$custom_vmm_cfg" validate; then
            fail "custom Firecracker binary fails config validation" "validate unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"Custom firecracker_bin"* ]]; then
            pass "custom Firecracker binary fails config validation"
        else
            fail "custom Firecracker binary fails config validation" "$HARNESS_ERR"
        fi

        # Shadow only this process's mount namespace, leaving the installed
        # release untouched. The real `coop up` entrypoint must reject a
        # modified pair before it creates an instance or a TAP.
        local corrupt_binary="$tmpdir/corrupt-managed-binary"
        local pair_ws="$tmpdir/pair-rejection-ws"
        local pair_name="${INSTANCE}-pair-rejection"
        mkdir -p "$pair_ws"
        sudo -n install -m 0755 /bin/false "$corrupt_binary"
        local pair_output="$tmpdir/pair-rejection-output"
        local component
        for component in firecracker jailer; do
            if sudo -n unshare -m --propagation private sh -c '
            mount --bind "$1" "/var/lib/coop/firecracker/v1.18.0/$2"
            if [ -n "$5" ]; then
                exec sudo -n -u "$3" env HOME="$4" "$6" --config "$5" up "$7" --name "$8" --no-agents
            fi
            exec sudo -n -u "$3" env HOME="$4" "$6" up "$7" --name "$8" --no-agents
        ' sh "$corrupt_binary" "$component" "$(id -un)" "$HOME" "$SUITE_CONFIG" "$BINARY" "$pair_ws" "$pair_name" >"$pair_output" 2>&1; then
                fail "modified managed $component blocks coop up" "up unexpectedly succeeded"
            elif [[ "$(cat "$pair_output")" == *"Managed $component differs from the pinned production release"* \
                && ! -e "$HOME/.coop/instances/$pair_name" ]]; then
                pass "modified managed $component blocks coop up before instance creation"
            else
                fail "modified managed $component blocks coop up" "$(tail -5 "$pair_output")"
            fi
        done
    fi
}

# ── Primary instance lifecycle ────────────────────────────────

test_selective_image() {
    echo ""
    echo "=== Phase: selective coding-agent image ==="
    local image="selective-codex" vm="${INSTANCE}-selective"
    local setup_args=()
    mkdir -p "$tmpdir/selective-ws"
    if [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]]; then
        cat > "$tmpdir/builder-witness.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
test -b /dev/vda
test / -ef /proc/1/root
grep -qw reboot=k /proc/cmdline
printf 'firecracker-builder\n' > /etc/coop-builder-witness
systemctl disable --now ssh.service coop-vsock-ssh.socket
EOF
        setup_args=(--post-install "$tmpdir/builder-witness.sh")
    fi

    local setup_started=$SECONDS
    if coop setup -y --image "$image" --agent codex --profile python \
        --guest-user vscode --rebuild "${setup_args[@]}"; then
        printf 'TIMING setup:codex-only %ds\n' "$((SECONDS - setup_started))"
        pass "Codex-only image setup"
    else
        fail "Codex-only image setup" "$HARNESS_ERR"
        return
    fi
    if coop images --json && printf '%s' "$HARNESS_OUT" | python3 -c '
import json, sys
images = json.load(sys.stdin)
assert next(i for i in images if i["name"] == "selective-codex")["agents"] == ["codex"]
print("IMAGE_SIZE codex-only", next(i for i in images if i["name"] == "selective-codex")["size_bytes"])
'; then
        pass "image JSON records only Codex"
    else
        fail "image JSON records only Codex" "$HARNESS_ERR"
    fi
    if coop setup -y --image "$image" --guest-user vscode "${setup_args[@]}" \
        && [[ "$HARNESS_ERR" == *"Template rootfs: up to date"* \
            || "$HARNESS_ERR" == *"Golden image '$image': up to date"* ]] \
        && coop images --json \
        && printf '%s' "$HARNESS_OUT" | python3 -c '
import json, sys
images = json.load(sys.stdin)
assert next(i for i in images if i["name"] == "selective-codex")["agents"] == ["codex"]
'; then
        pass "omitted setup selector preserves Codex-only image"
    else
        fail "omitted setup selector preserves Codex-only image" "$HARNESS_ERR"
    fi
    if [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]]; then
        local published_dir="$HOME/.coop/images/$image" published_inode published_config
        published_inode=$(stat -c %i "$published_dir/rootfs-template.ext4")
        published_config=$(sha256sum "$published_dir/template-config.json" | cut -d' ' -f1)
        if COOP_TEST_BUILDER_VM=0 coop_fails setup -y --image "$image" --guest-user vscode "${setup_args[@]}" \
            && [[ "$HARNESS_ERR" == *"different Linux provisioning mode"* \
                && "$HARNESS_ERR" == *"--rebuild"* ]] \
            && published_image_unchanged "$published_dir" "$published_inode" "$published_config"; then
            pass "switching builder images to chroot requires explicit rebuild"
        else
            fail "switching builder images to chroot requires explicit rebuild" "$HARNESS_ERR"
        fi
    fi
    if coop_fails setup -y --image "$image" --agent claude \
        && [[ "$HARNESS_ERR" == *"--rebuild"* ]]; then
        pass "selection change requires explicit rebuild"
    else
        fail "selection change requires explicit rebuild" "$HARNESS_ERR"
    fi

    if coop up "$tmpdir/selective-ws" --name "$vm" --image "$image" --no-github --no-prompt; then
        STARTED_INSTANCES+=("$vm")
        pass "Codex-only VM boots with agent bootstrap"
    else
        fail "Codex-only VM boots with agent bootstrap" "$HARNESS_ERR"
        return
    fi
    GUEST_INSTANCE="$vm"
    if [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]]; then
        if guest_exec grep -qx firecracker-builder /etc/coop-builder-witness; then
            pass "image provisioning ran inside the Firecracker guest"
        else
            fail "image provisioning ran inside the Firecracker guest" "$(guest_stderr)"
        fi
        local guest_name addresses expected_ip
        guest_name=$(guest_exec hostname) || guest_name=""
        expected_ip=$(expected_ip_from_index "$vm") || expected_ip=""
        addresses=$(guest_exec sh -c "ip -4 -o addr show dev eth0 | awk '{print \$4}'") || addresses=""
        if [[ "$guest_name" == "coop-$vm" && -n "$expected_ip" \
            && "$addresses" == "$expected_ip/24" ]] \
            && guest_exec systemctl is-enabled --quiet coop-instance-network.service; then
            pass "builder image applies instance IP and hostname inside the guest"
        else
            fail "builder image applies instance IP and hostname inside the guest" \
                "hostname=$guest_name, addresses=$addresses"
        fi
        local second_vm="${INSTANCE}-selective-two" second_ip second_addresses
        mkdir -p "$tmpdir/selective-ws-two"
        if coop up "$tmpdir/selective-ws-two" --name "$second_vm" --image "$image" --no-github --no-prompt; then
            STARTED_INSTANCES+=("$second_vm")
            GUEST_INSTANCE="$second_vm"
            second_ip=$(expected_ip_from_index "$second_vm") || second_ip=""
            second_addresses=$(guest_exec sh -c "ip -4 -o addr show dev eth0 | awk '{print \$4}'") || second_addresses=""
            if [[ -n "$second_ip" && "$second_ip" != "$expected_ip" \
                && "$second_addresses" == "$second_ip/24" \
                && "$(guest_exec hostname)" == "coop-$second_vm" ]]; then
                pass "two builder-image VMs use their distinct allocated IPs"
            else
                fail "two builder-image VMs use their distinct allocated IPs" \
                    "expected=$second_ip, addresses=$second_addresses"
            fi
            if coop destroy "$second_vm"; then
                pass "second builder-image VM cleanup"
            else
                fail "second builder-image VM cleanup" "$HARNESS_ERR"
            fi
            GUEST_INSTANCE="$vm"
        else
            fail "second builder-image VM boots" "$HARNESS_ERR"
        fi
    fi
    if guest_exec test -x /usr/local/bin/codex \
        && guest_exec test -x /usr/local/bin/codex-code-mode-host \
        && guest_exec test -x /usr/local/bin/codex-account \
        && guest_exec test -x /usr/bin/secret-tool; then
        pass "Codex CLI, Code Mode host and account support are installed"
    else
        fail "Codex CLI, Code Mode host and account support are installed" "$(guest_stderr)"
    fi
    if [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]] \
        && [[ "$(guest_exec id -un)" == vscode ]] \
        && guest_exec dpkg-query -W python3-pip python3-venv >/dev/null \
        && python3 - "$HOME/.coop/images/$image/template-config.json" <<'PY'
import json, sys
assert "python" in json.load(open(sys.argv[1]))["profiles"]
PY
    then
        pass "builder image preserves alternate user and Python profile"
    elif [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]]; then
        fail "builder image preserves alternate user and Python profile" "$(guest_stderr)"
    fi
    if guest_exec test ! -e /usr/local/bin/claude \
        && guest_exec test ! -e /usr/local/bin/grok \
        && guest_exec test ! -e /usr/local/bin/claude-yolo \
        && guest_exec test ! -e /usr/local/bin/grok-yolo; then
        pass "omitted agents have no managed binaries or shortcuts"
    else
        fail "omitted agents have no managed binaries or shortcuts" "$(guest_stderr)"
    fi
    if coop status "$vm" --json && printf '%s' "$HARNESS_OUT" | python3 -c '
import json, sys
assert json.load(sys.stdin)["agents"] == ["codex"]
'; then
        pass "VM status records only Codex"
    else
        fail "VM status records only Codex" "$HARNESS_ERR"
    fi
    if coop_fails claude "$vm" && [[ "$HARNESS_ERR" == *"does not include"* ]]; then
        pass "Claude launch rejects unavailable agent"
    else
        fail "Claude launch rejects unavailable agent" "$HARNESS_ERR"
    fi
    if coop_fails agent update "$vm" --agent claude \
        && [[ "$HARNESS_ERR" == *"does not include"* ]]; then
        pass "agent update rejects unavailable agent before updates"
    else
        fail "agent update rejects unavailable agent before updates" "$HARNESS_ERR"
    fi
    if coop_fails proxy setup --vm "$vm" --anthropic \
        && [[ "$HARNESS_ERR" == *"does not include"* ]]; then
        pass "proxy setup rejects unavailable provider before credential prompt"
    else
        fail "proxy setup rejects unavailable provider before credential prompt" "$HARNESS_ERR"
    fi
    if coop proxy status --vm "$vm" \
        && [[ "$HARNESS_OUT" =~ anthropic[[:space:]]+unavailable[[:space:]]in[[:space:]]this[[:space:]]image ]] \
        && [[ "$HARNESS_OUT" =~ openai[[:space:]]+(off|default|override) ]]; then
        pass "proxy status marks Anthropic unavailable and OpenAI available"
    else
        fail "proxy status marks Anthropic unavailable and OpenAI available" "$HARNESS_OUT $HARNESS_ERR"
    fi
    if coop stop "$vm" && coop start "$vm" --no-agents \
        && guest_exec test -x /usr/local/bin/codex \
        && guest_exec test ! -e /usr/local/bin/claude; then
        pass "Codex-only VM survives stop and restart"
    else
        fail "Codex-only VM survives stop and restart" "$HARNESS_ERR"
    fi
    if coop destroy "$vm"; then
        pass "Codex-only VM cleanup"
    else
        fail "Codex-only VM cleanup" "$HARNESS_ERR"
    fi
    unset GUEST_INSTANCE
}

builder_artifacts_absent() {
    local name="$1"
    [[ ! -e "$HOME/.coop/instances/$name" ]] \
        && ! ip -o link show | grep -Eq '(^|[[:space:]])tap[0-9]+:' \
        && [[ -z "$(systemctl --system --no-legend list-units --state=active 'coop-vmm-*' 2>/dev/null)" ]]
}

expected_ip_from_index() {
    python3 - "$HOME/.coop/instances/$1/instance.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as state:
    index = json.load(state)["index"]
assert type(index) is int and 0 <= index <= 252
print(f"172.16.0.{index + 2}")
PY
}

wait_for_builder_pid() {
    local name="$1"
    for _ in {1..240}; do
        [[ -f "$HOME/.coop/instances/$name/firecracker.pid" ]] && return 0
        sleep 1
    done
    return 1
}

wait_for_builder_hold() {
    local name="$1" setup_pid="$2" output="$3"
    for _ in {1..240}; do
        if [[ -f "$HOME/.coop/instances/$name/firecracker.pid" ]] \
            && grep -q 'Builder test hold inside provisioning unit' "$output" \
            && kill -0 "$setup_pid" 2>/dev/null; then
            return 0
        fi
        kill -0 "$setup_pid" 2>/dev/null || return 1
        sleep 1
    done
    return 1
}

published_image_unchanged() {
    local image_dir="$1" inode="$2" config_hash="$3"
    [[ "$(stat -c %i "$image_dir/rootfs-template.ext4")" == "$inode" \
        && "$(sha256sum "$image_dir/template-config.json" | cut -d' ' -f1)" == "$config_hash" ]]
}

test_builder_failure_recovery() {
    [[ "${COOP_TEST_BUILDER_VM:-0}" == 1 ]] || return 0
    echo ""
    echo "=== Phase: Firecracker builder failure and recovery ==="
    local image=selective-codex name image_dir original_inode original_config
    image_dir="$HOME/.coop/images/$image"
    name=$(cat "$HOME/.coop/firecracker-builder-name") || {
        fail "builder persisted recovery identity" "identity file is missing"
        return
    }
    original_inode=$(stat -c %i "$image_dir/rootfs-template.ext4")
    original_config=$(sha256sum "$image_dir/template-config.json" | cut -d' ' -f1)

    printf '#!/bin/bash\necho COOP_BUILDER_OUTPUT_CANARY\necho COOP_BUILDER_ERROR_CANARY >&2\nexit 23\n' > "$tmpdir/builder-fail.sh"
    if coop_fails setup -y --image "$image" --agent codex --rebuild \
        --post-install "$tmpdir/builder-fail.sh" \
        && [[ "$HARNESS_ERR" == *"Builder recipe exited with status 23"* ]] \
        && [[ "$HARNESS_ERR" != *COOP_BUILDER_OUTPUT_CANARY* \
            && "$HARNESS_ERR" != *COOP_BUILDER_ERROR_CANARY* \
            && "$HARNESS_OUT" != *COOP_BUILDER_OUTPUT_CANARY* \
            && "$HARNESS_OUT" != *COOP_BUILDER_ERROR_CANARY* ]] \
        && builder_artifacts_absent "$name"; then
        pass "failed builder provisioner tears down VM and TAP"
    else
        fail "failed builder provisioner tears down VM and TAP" "$HARNESS_ERR"
    fi
    if published_image_unchanged "$image_dir" "$original_inode" "$original_config"; then
        pass "failed builder leaves published image and metadata intact"
    else
        fail "failed builder leaves published image and metadata intact"
    fi

    printf '#!/bin/bash\nexit 0\n' > "$tmpdir/builder-early-exit.sh"
    if coop setup -y --image "$image" --agent codex --rebuild \
        --post-install "$tmpdir/builder-early-exit.sh" \
        && [[ "$(stat -c %i "$image_dir/rootfs-template.ext4")" != "$original_inode" ]] \
        && builder_artifacts_absent "$name"; then
        pass "successful post-install exit still finalizes and publishes builder image"
    else
        fail "successful post-install exit still finalizes and publishes builder image" "$HARNESS_ERR"
    fi
    local exit_vm="${INSTANCE}-builder-exit"
    if coop up "$tmpdir/selective-ws" --name "$exit_vm" --image "$image" --no-github --no-prompt; then
        STARTED_INSTANCES+=("$exit_vm")
        GUEST_INSTANCE="$exit_vm"
        if guest_exec grep -q '"version"' /etc/coop-template \
            && guest_exec systemctl is-enabled --quiet coop-instance-network.service \
            && [[ "$(guest_exec hostname)" == "coop-$exit_vm" ]]; then
            pass "post-install exit image boots with marker and instance network"
        else
            fail "post-install exit image boots with marker and instance network" "$(guest_stderr)"
        fi
        if coop destroy "$exit_vm"; then
            pass "post-install exit image VM cleanup"
        else
            fail "post-install exit image VM cleanup" "$HARNESS_ERR"
        fi
        unset GUEST_INSTANCE
    else
        fail "post-install exit image boots" "$HARNESS_ERR"
    fi
    original_inode=$(stat -c %i "$image_dir/rootfs-template.ext4")
    original_config=$(sha256sum "$image_dir/template-config.json" | cut -d' ' -f1)

    local timeout_output="$tmpdir/builder-timeout.log" setup_pid timeout_status=0
    COOP_TEST_BUILDER_HOLD_IN_UNIT=1 "$BINARY" --config "$SUITE_CONFIG" setup -y \
        --image "$image" --agent codex --rebuild --builder-timeout 300s \
        >"$timeout_output" 2>&1 &
    setup_pid=$!
    local saw_timeout_hold=0
    wait_for_builder_hold "$name" "$setup_pid" "$timeout_output" && saw_timeout_hold=1
    for _ in {1..150}; do
        kill -0 "$setup_pid" 2>/dev/null || break
        sleep 1
    done
    if kill -0 "$setup_pid" 2>/dev/null; then
        kill -KILL "$setup_pid" 2>/dev/null || true
    fi
    wait "$setup_pid" 2>/dev/null || timeout_status=$?
    if [[ "$saw_timeout_hold" == 1 && "$timeout_status" -ne 0 ]] \
        && grep -q 'Builder provisioning did not complete within' "$timeout_output" \
        && builder_artifacts_absent "$name" \
        && published_image_unchanged "$image_dir" "$original_inode" "$original_config"; then
        pass "live builder timeout tears down VM and TAP"
    else
        fail "live builder timeout tears down VM and TAP" "missing live hold, deadline error, or cleanup"
    fi

    COOP_TEST_BUILDER_HOLD_IN_UNIT=1 "$BINARY" --config "$SUITE_CONFIG" setup -y --image "$image" --agent codex \
        --rebuild >"$tmpdir/builder-interrupt.log" 2>&1 &
    setup_pid=$!
    if wait_for_builder_hold "$name" "$setup_pid" "$tmpdir/builder-interrupt.log" \
        && kill -TERM "$setup_pid" 2>/dev/null; then
        for _ in {1..120}; do
            kill -0 "$setup_pid" 2>/dev/null || break
            sleep 1
        done
        if kill -0 "$setup_pid" 2>/dev/null; then
            kill -KILL "$setup_pid" 2>/dev/null || true
        fi
        local interrupted_status=0
        wait "$setup_pid" 2>/dev/null || interrupted_status=$?
        if [[ "$interrupted_status" -ne 0 ]] \
            && grep -q 'Interrupted by signal' "$tmpdir/builder-interrupt.log" \
            && builder_artifacts_absent "$name" \
            && published_image_unchanged "$image_dir" "$original_inode" "$original_config"; then
            pass "handled interruption tears down builder"
        else
            fail "handled interruption tears down builder" "builder artifacts remain"
        fi
    else
        kill -KILL "$setup_pid" 2>/dev/null || true
        wait "$setup_pid" 2>/dev/null || true
        fail "handled interruption reaches a running builder" "builder PID did not appear"
    fi

    COOP_TEST_BUILDER_HOLD_IN_UNIT=1 "$BINARY" --config "$SUITE_CONFIG" setup -y --image "$image" --agent codex \
        --rebuild >"$tmpdir/builder-hard-kill.log" 2>&1 &
    setup_pid=$!
    if wait_for_builder_hold "$name" "$setup_pid" "$tmpdir/builder-hard-kill.log" \
        && kill -KILL "$setup_pid" 2>/dev/null; then
        wait "$setup_pid" 2>/dev/null || true
        if coop_fails setup -y --image "$image" --agent codex --rebuild --builder-timeout 1s \
            && builder_artifacts_absent "$name" \
            && published_image_unchanged "$image_dir" "$original_inode" "$original_config"; then
            pass "retry reclaims hard-interrupted builder before allocating a new one"
        else
            fail "retry reclaims hard-interrupted builder before allocating a new one" "$HARNESS_ERR"
        fi
    else
        kill -KILL "$setup_pid" 2>/dev/null || true
        wait "$setup_pid" 2>/dev/null || true
        fail "hard interruption reaches a running builder" "builder PID did not appear"
    fi
}

test_up_creates_primary_instance() {
    echo ""
    echo "=== Phase: up creates primary instance ==="

    # `--env` exercises the guest_env CLI -> config -> SendEnv path
    # end-to-end. `test_guest_environment` verifies the value is
    # visible inside the guest via `printenv`.
    local ignored_marker="/tmp/coop-devcontainer-ignored-$$"
    mkdir -p "$tmpdir/primary-ws/.devcontainer"
    cat > "$tmpdir/primary-ws/.devcontainer/devcontainer.json" <<EOF
{"containerEnv":{"COOP_TEST_DEVCONTAINER_IGNORED":"should-not-appear"},"postStartCommand":"touch $ignored_marker","postCreateCommand":"touch $ignored_marker"}
EOF
    local args=(
        up "$tmpdir/primary-ws" --name "$INSTANCE" --no-agents
        --env "COOP_TEST_GUEST_ENV=hello-from-cli"
    )
    if coop "${args[@]}"; then
        STARTED_INSTANCES+=("$INSTANCE")
        pass "up creates primary instance"
    else
        fail "up creates primary instance" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        echo "FATAL: primary instance creation failed, cannot continue"
        exit 1
    fi
    assert_lima_headless "after creation"

    # The explicit name reaches the backend consumer unchanged. This checks
    # more than constructor validation: Lima must create its prefixed VM, and
    # Firecracker must boot with the matching guest hostname.
    if [[ "$(uname -s)" == Darwin ]]; then
        if limactl list --json | python3 -c \
            'import json, sys; assert any(json.loads(line).get("name") == sys.argv[1] for line in sys.stdin if line.strip())' \
            "coop-$INSTANCE"; then
            pass "portable name reaches Lima instance"
        else
            fail "portable name reaches Lima instance" "expected prefixed VM name"
        fi
    else
        local guest_name
        guest_name=$(guest_exec hostname) || guest_name=""
        if [[ "$guest_name" == "coop-$INSTANCE" ]]; then
            pass "portable name reaches Firecracker guest hostname"
        else
            fail "portable name reaches Firecracker guest hostname" \
                "expected the coop-derived hostname"
        fi
    fi

    if [[ "$(uname -s)" == Linux ]]; then
        local instance_state="$HOME/.coop/instances/$INSTANCE/instance.json"
        if grep -q '"firecracker_control": "vsock"' "$instance_state"; then
            pass "new opt-in Firecracker instance persists vsock control mode"
        else
            fail "new opt-in Firecracker instance persists vsock control mode" \
                "state: $(cat "$instance_state" 2>/dev/null)"
        fi

        local firecracker_pid service_unit service_pid service_cgroup
        firecracker_pid=$(cat "$HOME/.coop/instances/$INSTANCE/firecracker.pid" 2>/dev/null || true)
        service_unit=$(systemctl whoami "$firecracker_pid" 2>/dev/null || true)
        service_pid=$(systemctl show --property=MainPID --value "$service_unit" 2>/dev/null || true)
        service_cgroup=$(systemctl show --property=ControlGroup --value "$service_unit" 2>/dev/null || true)
        if [[ "$firecracker_pid" =~ ^[1-9][0-9]*$ \
            && "$service_unit" == coop-vmm-*.service \
            && "$service_pid" == "$firecracker_pid" \
            && "$service_cgroup" == "/system.slice/$service_unit" ]] \
            && grep -Fq "$service_cgroup" "/proc/$firecracker_pid/cgroup"; then
            pass "Firecracker PID belongs to its systemd service and cgroup"
        else
            fail "Firecracker PID belongs to its systemd service and cgroup" \
                "unit=$service_unit pid=$service_pid cgroup=$service_cgroup"
        fi
        local journal_policy
        journal_policy=$(systemctl show \
            --property=StandardOutput,StandardError,LogRateLimitIntervalUSec,LogRateLimitBurst \
            "$service_unit" 2>/dev/null || true)
        if [[ "$journal_policy" == *"StandardOutput=journal"* \
            && "$journal_policy" == *"StandardError=journal"* \
            && "$journal_policy" == *"LogRateLimitIntervalUSec=30s"* \
            && "$journal_policy" == *"LogRateLimitBurst=1000"* ]]; then
            pass "supervised VMM output uses rate-limited journald streams"
        else
            fail "supervised VMM output uses rate-limited journald streams" \
                "systemd output policy differs from the launch contract"
        fi

        local jail_root="" host_uid vmm_uid vmm_gid vmm_groups vmm_caps vmm_bounding vmm_nnp vmm_seccomp
        host_uid=$(id -u)
        if [[ "$service_unit" =~ ^coop-vmm-[0-9]+-([0-9a-f]{64})-([0-9a-f]{32})\.service$ ]]; then
            jail_root="/var/lib/coop/j/$host_uid/firecracker/${BASH_REMATCH[1]:0:16}-${BASH_REMATCH[2]}/root"
        fi
        vmm_uid=$(sudo awk '/^Uid:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_gid=$(sudo awk '/^Gid:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_groups=$(sudo awk '/^Groups:/ {$1=""; gsub(/[[:space:]]/, ""); print}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_caps=$(sudo awk '/^CapEff:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_bounding=$(sudo awk '/^CapBnd:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_nnp=$(sudo awk '/^NoNewPrivs:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        vmm_seccomp=$(sudo awk '/^Seccomp:/ {print $2}' "/proc/$firecracker_pid/status" 2>/dev/null || true)
        local cap_net_admin=-1
        if [[ "$vmm_bounding" =~ ^[0-9a-fA-F]+$ ]]; then
            cap_net_admin=$((16#$vmm_bounding & (1 << 12)))
        fi
        if [[ "$vmm_uid" =~ ^[1-9][0-9]*$ \
            && "$vmm_uid" == "$vmm_gid" \
            && "$vmm_uid" != "$host_uid" \
            && -z "$vmm_groups" \
            && "$vmm_caps" == 0000000000000000 \
            && "$vmm_nnp" == 1 \
            && "$vmm_seccomp" == 2 \
            && "$cap_net_admin" == 0 ]]; then
            pass "jailed VMM runs as an unprivileged identity without groups or capabilities and with seccomp"
        else
            fail "jailed VMM runs as an unprivileged identity without groups or capabilities and with seccomp" \
                "uid=$vmm_uid gid=$vmm_gid groups=$vmm_groups caps=$vmm_caps bounding=$vmm_bounding nnp=$vmm_nnp seccomp=$vmm_seccomp"
        fi
        if [[ -d "$jail_root" \
            && "$(sudo stat -Lc '%d:%i' "/proc/$firecracker_pid/root" 2>/dev/null)" == "$(sudo stat -Lc '%d:%i' "$jail_root" 2>/dev/null)" \
            && "$(sudo stat -Lc '%d:%i' "/proc/$firecracker_pid/root/rootfs.ext4" 2>/dev/null)" == "$(stat -Lc '%d:%i' "$HOME/.coop/instances/$INSTANCE/rootfs.ext4" 2>/dev/null)" \
            && -f "$jail_root/kernel" \
            && ! -e "$jail_root/etc/shadow" \
            && ! -e "$jail_root/var/lib/coop" ]]; then
            pass "jailed VMM root and disk binding exclude host and peer files"
        else
            fail "jailed VMM root and disk binding exclude host and peer files" "jail_root=$jail_root"
        fi
        local all_threads_filtered=true task_status
        for task_status in /proc/"$firecracker_pid"/task/*/status; do
            if [[ "$(sudo awk '/^Seccomp:/ {print $2}' "$task_status" 2>/dev/null)" != 2 ]]; then
                all_threads_filtered=false
            fi
        done
        if [[ "$all_threads_filtered" == true ]]; then
            pass "Firecracker applies seccomp to every observed VMM thread"
        else
            fail "Firecracker applies seccomp to every observed VMM thread"
        fi
        local instance_index tap_owner
        instance_index=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index"])' "$instance_state")
        tap_owner=$(ip tuntap show dev "tap${instance_index}" 2>/dev/null || true)
        if [[ "$tap_owner" == *"user $vmm_uid"* ]]; then
            pass "persistent TAP is owned by the jailed VMM identity"
        else
            fail "persistent TAP is owned by the jailed VMM identity" "tap=$tap_owner uid=$vmm_uid"
        fi
    fi

    local copied_file="" env_value=""
    if copied_file=$(guest_exec cat /workspace/.devcontainer/devcontainer.json) \
        && [[ "$copied_file" == *COOP_TEST_DEVCONTAINER_IGNORED* ]]; then
        pass "project devcontainer file reaches the guest as ordinary workspace data"
    else
        fail "project devcontainer file reaches the guest as ordinary workspace data" \
            "content: $copied_file; stderr: $(guest_stderr)"
    fi
    if env_value=$(guest_exec /bin/sh -c 'printf "%s" "${COOP_TEST_DEVCONTAINER_IGNORED-unset}"') \
        && [[ "$env_value" == "unset" ]]; then
        pass "up ignores discovered devcontainer containerEnv"
    else
        fail "up ignores discovered devcontainer containerEnv" \
            "value: $env_value; stderr: $(guest_stderr)"
    fi
    if guest_exec /usr/bin/test ! -e "$ignored_marker"; then
        pass "up ignores discovered devcontainer postStartCommand and postCreateCommand"
    else
        fail "up ignores discovered devcontainer postStartCommand and postCreateCommand" \
            "marker exists or guest check failed: $(guest_stderr)"
    fi
}

test_firecracker_rejects_pid_outside_service_cgroup() {
    [[ "$(uname -s)" == Linux ]] || return 0
    echo ""
    echo "=== Phase: mismatched Firecracker service cgroup ==="

    local pid unit group child
    pid=$(cat "$HOME/.coop/instances/$INSTANCE/firecracker.pid" 2>/dev/null || true)
    unit=$(systemctl whoami "$pid" 2>/dev/null || true)
    if [[ ! "$pid" =~ ^[1-9][0-9]*$ || "$unit" != coop-vmm-*.service ]]; then
        fail "mismatched cgroup fixture has a supervised Firecracker PID"
        return
    fi
    group="/sys/fs/cgroup/system.slice/$unit"
    child="$group/coop-test-mismatch"
    if ! sudo -n mkdir "$child"; then
        fail "create child cgroup for Firecracker identity check"
        return
    fi
    if ! printf '%s\n' "$pid" | sudo -n tee "$child/cgroup.procs" >/dev/null; then
        fail "move Firecracker PID into child cgroup"
        sudo -n rmdir "$child" 2>/dev/null || true
        return
    fi

    if [[ "$(cat "/proc/$pid/cgroup" 2>/dev/null)" != "0::/system.slice/$unit/coop-test-mismatch" ]]; then
        fail "mismatched cgroup fixture moved the Firecracker PID"
    elif coop_fails status "$INSTANCE" \
        && [[ "$HARNESS_ERR" == *"outside its systemd cgroup"* ]]; then
        pass "status rejects a Firecracker PID outside its service cgroup"
    else
        fail "status rejects a Firecracker PID outside its service cgroup" \
            "status succeeded or failed for a different reason"
    fi

    if ! printf '%s\n' "$pid" | sudo -n tee "$group/cgroup.procs" >/dev/null \
        || ! sudo -n rmdir "$child"; then
        fail "restore Firecracker PID to its service cgroup"
        return
    fi
    if coop status "$INSTANCE"; then
        pass "status succeeds after restoring the Firecracker service cgroup"
    else
        fail "status succeeds after restoring the Firecracker service cgroup" \
            "stderr: $HARNESS_ERR"
    fi
}

test_failed_firecracker_exec_preserves_disk_and_cleans_tap() {
    [[ "$(uname -s)" == Linux ]] || return 0
    echo ""
    echo "=== Phase: failed Firecracker boot cleanup ==="

    local failed_name="${INSTANCE}-bad-kernel"
    local failed_ws="$tmpdir/bad-kernel-ws"
    local failed_cfg="$tmpdir/bad-kernel.toml"
    local bad_kernel="$tmpdir/not-a-kernel"
    mkdir -p "$failed_ws"
    printf 'not a kernel\n' > "$bad_kernel"
    cat > "$failed_cfg" <<EOF
[grok]
config_dir = false
[vm]
firecracker_control = "vsock"
kernel_path = "$bad_kernel"
EOF
    if ! coop up "$failed_ws" --name "$failed_name" --no-agents; then
        fail "prepare stopped instance for failed boot" "$HARNESS_ERR"
        if [[ -d "$HOME/.coop/instances/$failed_name" ]]; then
            STARTED_INSTANCES+=("$failed_name")
        fi
        return
    fi
    STARTED_INSTANCES+=("$failed_name")
    if ! coop stop "$failed_name"; then
        fail "prepare stopped instance for failed boot" "$HARNESS_ERR"
        return
    fi
    local failed_dir="$HOME/.coop/instances/$failed_name"
    local runtime_state="$failed_dir/firecracker.runtime.json"
    local disk_identity
    disk_identity=$(stat -Lc '%d:%i' "$failed_dir/rootfs.ext4")
    local config_before
    config_before=$(sha256sum "$failed_dir/vm_config.json" | cut -d' ' -f1)
    local failed_index
    failed_index=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index"])' "$failed_dir/instance.json")
    printf '%s\n' '{"version":2,"launcher":"jailer"}' > "$runtime_state"
    if coop start "$failed_name" --no-agents; then
        fail "unknown Firecracker runtime version blocks launch" "start unexpectedly succeeded"
    elif [[ "$HARNESS_ERR" == *"Unsupported Firecracker runtime state"* \
        && ! -e "$failed_dir/firecracker.pid" \
        && "$(stat -Lc '%d:%i' "$failed_dir/rootfs.ext4")" == "$disk_identity" \
        && "$(sha256sum "$failed_dir/vm_config.json" | cut -d' ' -f1)" == "$config_before" \
        && ! -e "/sys/class/net/tap${failed_index}" ]]; then
        pass "unknown Firecracker runtime version blocks launch before config or TAP changes"
    else
        fail "unknown Firecracker runtime version blocks launch" "$HARNESS_ERR"
    fi
    rm -f "$runtime_state" # Model a stopped instance created before jailed launch.
    local broken_bridge_cfg="$tmpdir/broken-bridge.toml"
    cp "$SUITE_CONFIG" "$broken_bridge_cfg"
    printf '\n[network.host_tools]\nbridge = "/bin/false"\n' >> "$broken_bridge_cfg"
    if coop --config "$broken_bridge_cfg" start "$failed_name" --no-agents; then
        fail "partial TAP setup rolls back on stopped restart" "start unexpectedly succeeded"
    elif [[ "$HARNESS_ERR" == *"Failed to isolate TAP"* \
        && ! -e "/sys/class/net/tap${failed_index}" \
        && ! -e "$failed_dir/firecracker.pid" \
        && "$(stat -Lc '%d:%i' "$failed_dir/rootfs.ext4")" == "$disk_identity" ]]; then
        pass "partial TAP setup rolls back on stopped restart"
    else
        fail "partial TAP setup rolls back on stopped restart" "$HARNESS_ERR"
    fi
    if coop --config "$failed_cfg" start "$failed_name" --no-agents; then
        fail "invalid kernel fails after Firecracker service exec" "start unexpectedly succeeded"
    elif [[ "$HARNESS_ERR" == *"Firecracker VMM exited"* ]]; then
        pass "invalid kernel fails after Firecracker service exec"
    else
        fail "invalid kernel fails after Firecracker service exec" "$HARNESS_ERR"
    fi
    printf 'not json\n' > "$failed_dir/web-editor.json"
    if coop logs "$failed_name" \
        && [[ -n "$HARNESS_OUT" \
        && "$HARNESS_OUT" != *"Could not save the stopped Firecracker journal"* \
        && "$(cat "$failed_dir/web-editor.json")" == 'not json' ]]; then
        pass "stopped Firecracker VM exposes its saved boot diagnostics through coop logs"
    else
        fail "stopped Firecracker VM exposes its saved boot diagnostics through coop logs" "$HARNESS_ERR"
    fi
    rm -f "$failed_dir/web-editor.json"

    if [[ -f "$failed_dir/rootfs.ext4" && ! -e "$failed_dir/firecracker.pid" \
        && "$(stat -Lc '%d:%i' "$failed_dir/rootfs.ext4")" == "$disk_identity" \
        && "$(jq -r '.version | tostring' "$runtime_state" 2>/dev/null)" == 1 \
        && "$(jq -r '.launcher' "$runtime_state" 2>/dev/null)" == jailer ]]; then
        pass "failed Firecracker boot retains disk and publishes atomic jailed state"
    else
        fail "failed Firecracker boot retains disk and publishes atomic jailed state"
    fi
    if [[ -f "$failed_dir/instance.json" ]]; then
        if ! ip link show "tap${failed_index}" >/dev/null 2>&1; then
            pass "failed Firecracker boot removes its TAP after confirmed exit"
        else
            fail "failed Firecracker boot removes its TAP after confirmed exit"
        fi
    fi

    if coop start "$failed_name" --no-agents; then
        pass "failed Firecracker boot retries with the preserved disk"
        if ! coop stop "$failed_name"; then
            fail "stop retried Firecracker instance" "$HARNESS_ERR"
        fi
    else
        fail "failed Firecracker boot retries with the preserved disk" "$HARNESS_ERR"
    fi
    if coop destroy "$failed_name"; then
        untrack_instance "$failed_name"
    else
        fail "destroy failed-boot instance" "$HARNESS_ERR"
    fi
}

test_abrupt_launcher_exit_keeps_supervised_vm_manageable() {
    [[ "$(uname -s)" == Linux ]] || return 0
    echo ""
    echo "=== Phase: abrupt launcher exit ==="

    local abrupt_name="${INSTANCE}-abrupt"
    local abrupt_ws="$tmpdir/abrupt-ws"
    local abrupt_dir="$HOME/.coop/instances/$abrupt_name"
    mkdir -p "$abrupt_ws"
    "$BINARY" --config "$SUITE_CONFIG" up "$abrupt_ws" --name "$abrupt_name" --no-agents \
        > "$tmpdir/abrupt-launch.log" 2>&1 &
    local launcher_pid=$!
    local vmm_pid="" service_unit=""
    for _ in {1..600}; do
        vmm_pid=$(cat "$abrupt_dir/firecracker.pid" 2>/dev/null || true)
        if [[ "$vmm_pid" =~ ^[1-9][0-9]*$ ]]; then
            service_unit=$(systemctl whoami "$vmm_pid" 2>/dev/null || true)
            [[ "$service_unit" == coop-vmm-*.service ]] && break
        fi
        if ! kill -0 "$launcher_pid" 2>/dev/null; then break; fi
        sleep 0.1
    done
    if [[ "$service_unit" != coop-vmm-*.service ]]; then
        fail "launcher reaches a supervised Firecracker service" "service=$service_unit"
        kill -TERM "$launcher_pid" 2>/dev/null || true
        wait "$launcher_pid" 2>/dev/null || true
        coop destroy "$abrupt_name" || true
        return
    fi
    kill -KILL "$launcher_pid" 2>/dev/null || true
    wait "$launcher_pid" 2>/dev/null || true
    STARTED_INSTANCES+=("$abrupt_name")
    if coop status "$abrupt_name" \
        && [[ "$HARNESS_OUT" == *"Service: $service_unit"* ]] \
        && [[ -f "$abrupt_dir/rootfs.ext4" ]]; then
        pass "supervised VMM survives launcher SIGKILL with its disk"
    else
        fail "supervised VMM survives launcher SIGKILL with its disk" \
            "status=$HARNESS_OUT stderr=$HARNESS_ERR"
    fi
    if coop stop "$abrupt_name" && coop destroy "$abrupt_name"; then
        pass "coop stops and destroys VMM after launcher SIGKILL"
        untrack_instance "$abrupt_name"
    else
        fail "coop stops and destroys VMM after launcher SIGKILL" "$HARNESS_ERR"
    fi
}

test_start_rejects_missing_instance() {
    echo ""
    echo "=== Phase: start rejects missing instance ==="

    local missing="${INSTANCE}-missing"
    if coop_fails start "$missing" --no-agents; then
        pass "start rejects missing instance"
    else
        fail "start rejects missing instance" "should have failed"
        coop destroy "$missing" 2>/dev/null || true
    fi
}

test_duplicate_name() {
    echo ""
    echo "=== Phase: duplicate instance name ==="

    local other_ws="$tmpdir/duplicate-ws"
    mkdir -p "$other_ws"
    if coop_fails up "$other_ws" --name "$INSTANCE" --no-agents; then
        pass "rejects duplicate instance name"
    else
        fail "rejects duplicate instance name" "should have failed"
        # Clean up the accidental second instance
        coop destroy "$INSTANCE" 2>/dev/null || true
    fi

    if coop_fails up "$tmpdir/primary-ws" --name "${INSTANCE}-other" --no-agents; then
        pass "rejects mismatched name for existing project"
    else
        fail "rejects mismatched name for existing project" "should have failed"
        coop destroy "${INSTANCE}-other" 2>/dev/null || true
    fi
}

test_status_running() {
    echo ""
    echo "=== Phase: status (running) ==="

    if coop status "$INSTANCE"; then
        pass "status exits 0"
    else
        fail "status exits 0" "exit code: $?"
    fi

    if echo "$HARNESS_OUT" | grep -qi "running"; then
        pass "status reports running"
    else
        fail "status reports running" "got: $HARNESS_OUT"
    fi

    # Resource usage: load average is a non-negative decimal
    local load
    load=$(echo "$HARNESS_OUT" | sed -n 's/.*Load: \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' | head -1)
    if [[ -n "$load" ]]; then
        pass "status shows load average ($load)"
    else
        fail "status shows load average" "got: $HARNESS_OUT"
    fi

    # Resource usage: memory total > 0 and used <= total
    # Format: "Mem: <used>/<total> MiB (<pct>%)"
    local mem_used mem_total
    mem_used=$(echo "$HARNESS_OUT" | sed -n 's/.*Mem: \([0-9][0-9]*\)\/.*/\1/p' | head -1)
    mem_total=$(echo "$HARNESS_OUT" | sed -n 's/.*Mem: [0-9][0-9]*\/\([0-9][0-9]*\) MiB.*/\1/p' | head -1)
    if [[ -n "$mem_total" && "$mem_total" -gt 0 && -n "$mem_used" && "$mem_used" -le "$mem_total" ]]; then
        pass "status shows valid memory (${mem_used}/${mem_total} MiB)"
    else
        fail "status shows valid memory" "used=$mem_used total=$mem_total from: $HARNESS_OUT"
    fi

    # Resource usage: disk total > 0 and used <= total
    # Format: "Disk: <used>/<total> MiB (<pct>%)"
    local disk_used disk_total
    disk_used=$(echo "$HARNESS_OUT" | sed -n 's/.*Disk: \([0-9][0-9]*\)\/.*/\1/p' | head -1)
    disk_total=$(echo "$HARNESS_OUT" | sed -n 's/.*Disk: [0-9][0-9]*\/\([0-9][0-9]*\) MiB.*/\1/p' | head -1)
    if [[ -n "$disk_total" && "$disk_total" -gt 0 && -n "$disk_used" && "$disk_used" -le "$disk_total" ]]; then
        pass "status shows valid disk (${disk_used}/${disk_total} MiB)"
    else
        fail "status shows valid disk" "used=$disk_used total=$disk_total from: $HARNESS_OUT"
    fi

    # The PID must be the VMM, not the `sudo` wrapper: a wrapper PID makes
    # stop()'s SIGKILL fallback orphan the VM. Firecracker only.
    if [[ "$(uname -s)" != "Darwin" ]]; then
        local fc_pid comm=""
        fc_pid=$(echo "$HARNESS_OUT" | sed -n 's/.*PID: \([0-9][0-9]*\).*/\1/p' | head -1)
        if [[ -n "$fc_pid" ]]; then
            comm=$(cat "/proc/$fc_pid/comm" 2>/dev/null || true)
        fi
        if [[ "$comm" == *firecracker* ]]; then
            pass "status PID is the firecracker process (pid $fc_pid)"
        else
            fail "status PID is the firecracker process" \
                "pid=${fc_pid:-<none>} comm=${comm:-<unreadable>} from: $HARNESS_OUT"
        fi
    else
        skip "status PID is the firecracker process" "Firecracker-only"
    fi

    # JSON output: HARNESS_OUT captures stdout only (tracing stays on stderr),
    # so `coop status --json` must be clean, parseable JSON. This exercises the
    # real stdout/stderr split on both backends.
    if coop status "$INSTANCE" --json; then
        if command -v jq >/dev/null 2>&1; then
            if echo "$HARNESS_OUT" | jq -e '.state == "running"' >/dev/null; then
                pass "status --json reports running state"
            else
                fail "status --json reports running state" "got: $HARNESS_OUT"
            fi
            if echo "$HARNESS_OUT" | jq -e '.usage.mem_total_mib > 0' >/dev/null; then
                pass "status --json carries usage"
            else
                fail "status --json carries usage" "got: $HARNESS_OUT"
            fi
        elif echo "$HARNESS_OUT" | grep -q '"state": "running"'; then
            pass "status --json reports running state (no jq)"
        else
            fail "status --json reports running state (no jq)" "got: $HARNESS_OUT"
        fi
    else
        fail "status --json exits 0" "exit code: $?"
    fi

    # Bare `--json` (no name) emits a JSON array of the common shape.
    if coop status --json && command -v jq >/dev/null 2>&1; then
        if echo "$HARNESS_OUT" | jq -e 'type == "array" and (.[0].state | test("running|stopped"))' >/dev/null; then
            pass "status --json (all) emits an array"
        else
            fail "status --json (all) emits an array" "got: $HARNESS_OUT"
        fi
    fi

    # The final two columns of the running row are memory and disk usage.
    if coop status; then
        local mem_pct="" disk_pct="" usage
        usage=$(sed -n '/^Running$/,/^Stopped$/p' <<<"$HARNESS_OUT" |
            awk -v name="$INSTANCE" 'NF >= 5 && ($1 "") == (name "") { print $(NF-1), $NF }')
        if [[ "$usage" =~ ^([0-9]+)%[[:space:]]+([0-9]+)%$ ]]; then
            mem_pct=${BASH_REMATCH[1]}
            disk_pct=${BASH_REMATCH[2]}
        fi
        if [[ -n "$mem_pct" && "$mem_pct" -le 100 && -n "$disk_pct" && "$disk_pct" -le 100 ]]; then
            pass "status list shows resource summary (mem=${mem_pct}% disk=${disk_pct}%)"
        else
            fail "status list shows resource summary" "mem_pct=$mem_pct disk_pct=$disk_pct from: $HARNESS_OUT"
        fi
    else
        fail "status list exits 0" "exit code: $?"
    fi
}

test_list_running() {
    echo ""
    echo "=== Phase: list (running) ==="

    if coop list; then
        pass "list exits 0"
    else
        fail "list exits 0" "exit code: $?"
    fi

    if echo "$HARNESS_OUT" | grep -qE "^NAME +NETWORK\$"; then
        pass "list prints NAME/NETWORK header"
    else
        fail "list prints NAME/NETWORK header" "got: $HARNESS_OUT"
    fi

    local expected_network="open"
    if [[ "$(uname -s)" == "Darwin" ]]; then
        expected_network="n/a"
    fi
    if echo "$HARNESS_OUT" | sed -n '/^Running$/,/^Stopped$/p' | grep -qE "^${INSTANCE} +${expected_network}\$"; then
        pass "list shows instance as running"
    else
        fail "list shows instance as running" "got: $HARNESS_OUT"
    fi

    # JSON output: parseable array with the running instance.
    if coop list --json; then
        if command -v jq >/dev/null 2>&1; then
            if echo "$HARNESS_OUT" | jq -e --arg n "$INSTANCE" \
                'any(.[]; .name == $n and .state == "running")' >/dev/null; then
                pass "list --json shows instance running"
            else
                fail "list --json shows instance running" "got: $HARNESS_OUT"
            fi
        elif echo "$HARNESS_OUT" | grep -q '"state": "running"'; then
            pass "list --json shows running (no jq)"
        else
            fail "list --json shows running (no jq)" "got: $HARNESS_OUT"
        fi
    else
        fail "list --json exits 0" "exit code: $?"
    fi
}

test_auto_resolve_running() {
    echo ""
    echo "=== Phase: auto-resolve (single running) ==="

    # With exactly one running instance, commands should work without
    # specifying a name. This tests the resolve_running logic.
    # Skip if other instances exist (pre-existing state from outside test).

    local running_count
    running_count=$(RUST_LOG=off "$BINARY" list --json 2>/dev/null | grep -c '"state": "running"' || true)

    if [[ "$running_count" -ne 1 ]]; then
        skip "shell auto-resolves single running instance" "$running_count running (need exactly 1)"
        skip "exec auto-resolves single running instance" "skipped (need exactly 1 running)"
        return
    fi

    # shell without name should auto-select the single running instance
    local output
    if output=$(RUST_LOG=off "$BINARY" shell -- echo "auto-resolve-works" 2>/dev/null); then
        pass "shell auto-resolves single running instance"
        if echo "$output" | grep -q "auto-resolve-works"; then
            pass "shell auto-resolve returns correct output"
        else
            fail "shell auto-resolve returns correct output" "got: $output"
        fi
    else
        fail "shell auto-resolves single running instance" "exit code: $?"
    fi

    # exec without an instance name should also auto-select
    if output=$(RUST_LOG=off "$BINARY" exec -- echo "exec-auto" 2>/dev/null); then
        pass "exec auto-resolves single running instance"
        if echo "$output" | grep -q "exec-auto"; then
            pass "exec auto-resolve returns correct output"
        else
            fail "exec auto-resolve returns correct output" "got: $output"
        fi
    else
        fail "exec auto-resolves single running instance" "exit code: $?"
    fi
}

test_shell_connectivity() {
    echo ""
    echo "=== Phase: shell connectivity ==="

    local output
    if output=$(guest_exec echo "hello-from-guest"); then
        pass "shell connects to guest"
    else
        fail "shell connects to guest" "stderr: $(guest_stderr)"
        return
    fi

    if echo "$output" | grep -q "hello-from-guest"; then
        pass "shell command output correct"
    else
        fail "shell command output correct" "got: $output"
    fi

    if output=$(printf 'coop-stdin-sentinel\n' | guest_exec sh -c 'IFS= read -r line; printf "%s" "$line"'); then
        if [[ "$output" == "coop-stdin-sentinel" ]]; then
            pass "shell command forwards piped stdin"
        else
            fail "shell command forwards piped stdin" "got: $output"
        fi
    else
        fail "shell command forwards piped stdin" "stderr: $(guest_stderr)"
    fi
}

test_firecracker_vsock_transport() {
    echo ""
    echo "=== Phase: Firecracker vsock transport ==="

    if [[ "$(uname -s)" != Linux ]]; then
        skip "Firecracker vsock transport" "Firecracker-only"
        return
    fi

    if guest_exec systemctl is-active --quiet coop-vsock-ssh.socket; then
        pass "guest AF_VSOCK SSH listener is active"
    else
        fail "guest AF_VSOCK SSH listener is active" "stderr: $(guest_stderr)"
        return
    fi

    local socket_path="$HOME/.coop/instances/$INSTANCE/vsock.sock"
    local proxy_command
    printf -v proxy_command '%q __vsock-proxy --socket %q --port 22' \
        "$BINARY" "$socket_path"
    local output
    if output=$(_timeout 30 ssh \
        -F none \
        -o BatchMode=yes \
        -o ConnectTimeout=10 \
        -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null \
        -o GlobalKnownHostsFile=/dev/null \
        -o IdentitiesOnly=yes \
        -o IdentityAgent=none \
        -o "IdentityFile=$HOME/.coop/vm_key" \
        -o "ProxyCommand=$proxy_command" \
        ubuntu@coop-vsock printf vsock-control-ok 2>"$tmpdir/vsock-ssh-stderr"); then
        if [[ "$output" == "vsock-control-ok" ]]; then
            pass "OpenSSH reaches the guest through the Rust vsock ProxyCommand"
        else
            fail "OpenSSH reaches the guest through the Rust vsock ProxyCommand" \
                "unexpected output: $output"
        fi
    else
        fail "OpenSSH reaches the guest through the Rust vsock ProxyCommand" \
            "$(cat "$tmpdir/vsock-ssh-stderr" 2>/dev/null)"
    fi
}

# Exercises `coop ssh-config`: it installs a `coop-<name>` alias into
# ~/.ssh/config, the alias works with plain ssh, the block survives `stop`
# and is refreshed on `start` (the Lima port changes per boot), and
# `--clean` removes it. Self-contained: leaves the instance running.
test_ssh_config() {
    echo ""
    echo "=== Phase: ssh-config alias ==="

    local marker="# coop START coop-$INSTANCE"
    local ssh_cfg="$HOME/.ssh/config"

    if coop ssh-config "$INSTANCE"; then
        pass "ssh-config exits 0"
    else
        fail "ssh-config exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    if grep -qF "$marker" "$ssh_cfg" 2>/dev/null; then
        pass "ssh-config writes marker block"
    else
        fail "ssh-config writes marker block" "no marker in $ssh_cfg"
    fi

    if _timeout 30 ssh "coop-$INSTANCE" echo "ssh-config-ok" 2>/dev/null | grep -q "ssh-config-ok"; then
        pass "plain ssh via coop-$INSTANCE alias connects"
    else
        fail "plain ssh via coop-$INSTANCE alias connects" "ssh through alias failed"
    fi

    coop stop "$INSTANCE" || true
    if grep -qF "$marker" "$ssh_cfg" 2>/dev/null; then
        pass "ssh-config block survives stop"
    else
        fail "ssh-config block survives stop" "marker removed by stop"
    fi

    if coop start "$INSTANCE" --no-agents; then
        if _timeout 30 ssh "coop-$INSTANCE" echo "refreshed-ok" 2>/dev/null | grep -q "refreshed-ok"; then
            pass "ssh alias works after restart (block refreshed)"
        else
            fail "ssh alias works after restart (block refreshed)" "alias stale after restart"
        fi
    else
        fail "restart for ssh-config refresh exits 0" "stderr: $HARNESS_ERR"
    fi

    if coop ssh-config "$INSTANCE" --clean; then
        if grep -qF "$marker" "$ssh_cfg" 2>/dev/null; then
            fail "ssh-config --clean removes block" "marker still present"
        else
            pass "ssh-config --clean removes block"
        fi
    else
        fail "ssh-config --clean exits 0" "stderr: $HARNESS_ERR"
    fi
}

# Exercises the host-side half of `coop editor` against a live VM. Stub editor
# CLIs make the phase hermetic (no GUI is opened) while still pinning the argv
# contract for VS Code and Zed, URL encoding, and SSH-config setup.
test_editor() {
    echo ""
    echo "=== Phase: editor launch ==="

    local editor_dir="$tmpdir/editor-bin"
    local editor_log="$tmpdir/editor-argv"
    local marker="# coop START coop-$INSTANCE"
    local ssh_cfg="$HOME/.ssh/config"
    mkdir -p "$editor_dir"

    cat >"$editor_dir/zed" <<'STUB'
#!/bin/sh
printf '%s\n' "$@" > "$COOP_TEST_EDITOR_LOG"
STUB
    cat >"$editor_dir/code" <<'STUB'
#!/bin/sh
printf '%s\n' "$@" > "$COOP_TEST_EDITOR_LOG"
STUB
    chmod +x "$editor_dir/zed" "$editor_dir/code"

    local zed_project='/workspace/editor path#part%done?'
    if COOP_TEST_EDITOR_LOG="$editor_log" PATH="$editor_dir:$PATH" \
        coop editor "$INSTANCE" --editor zed --project "$zed_project"; then
        pass "editor --editor zed exits 0"
    else
        fail "editor --editor zed exits 0" "stderr: $HARNESS_ERR"
        coop editor "$INSTANCE" --clean >/dev/null 2>&1 || true
        return
    fi

    local expected_zed="ssh://coop-$INSTANCE/workspace/editor%20path%23part%25done%3F"
    if [[ "$(cat "$editor_log" 2>/dev/null)" == "$expected_zed" ]]; then
        pass "editor passes Zed an encoded SSH URL"
    else
        fail "editor passes Zed an encoded SSH URL" \
            "expected=$expected_zed got=$(cat "$editor_log" 2>/dev/null)"
    fi

    if grep -qF "$marker" "$ssh_cfg" 2>/dev/null; then
        pass "editor installs the shared SSH alias"
    else
        fail "editor installs the shared SSH alias" "no marker in $ssh_cfg"
    fi

    : >"$editor_log"
    if COOP_TEST_EDITOR_LOG="$editor_log" PATH="$editor_dir:$PATH" \
        coop editor "$INSTANCE" --project /workspace/auto; then
        pass "editor auto-detection exits 0"
    else
        fail "editor auto-detection exits 0" "stderr: $HARNESS_ERR"
    fi

    local editor_argv
    editor_argv=$(cat "$editor_log" 2>/dev/null)
    if [[ "$editor_argv" == $'--remote\nssh-remote+coop-'"$INSTANCE"$'\n/workspace/auto' ]]; then
        pass "editor auto-detection tries VS Code first"
    else
        fail "editor auto-detection tries VS Code first" "got: $editor_argv"
    fi

    : >"$editor_log"
    if COOP_TEST_EDITOR_LOG="$editor_log" PATH="$editor_dir:$PATH" \
        coop editor "$INSTANCE" --editor code --project /workspace/code; then
        pass "editor --editor code exits 0"
    else
        fail "editor --editor code exits 0" "stderr: $HARNESS_ERR"
    fi

    editor_argv=$(cat "$editor_log" 2>/dev/null)
    if [[ "$editor_argv" == $'--remote\nssh-remote+coop-'"$INSTANCE"$'\n/workspace/code' ]]; then
        pass "editor --editor code passes the VS Code Remote-SSH arguments"
    else
        fail "editor --editor code passes the VS Code Remote-SSH arguments" "got: $editor_argv"
    fi

    # Leave the SSH config in the same clean state this phase inherited from
    # test_ssh_config, so later restart tests do not accidentally cover alias
    # refresh merely because this test ran.
    if coop editor "$INSTANCE" --clean; then
        if grep -qF "$marker" "$ssh_cfg" 2>/dev/null; then
            fail "editor --clean removes its SSH block" "marker still present"
        else
            pass "editor --clean removes its SSH block"
        fi
    else
        fail "editor --clean exits 0" "stderr: $HARNESS_ERR"
    fi
}

test_exec() {
    echo ""
    echo "=== Phase: exec ==="

    local output
    if output=$(coop_exec echo "exec-works"); then
        pass "exec exits 0"
    else
        fail "exec exits 0"
        return
    fi

    if echo "$output" | grep -q "exec-works"; then
        pass "exec captures stdout"
    else
        fail "exec captures stdout" "got: $output"
    fi

    local stream_stdout="$tmpdir/exec-stream-stdout"
    local stream_done="$tmpdir/exec-stream-done"
    : >"$tmpdir/guest_stderr"
    (
        local stream_rc=0
        coop_exec sh -c \
            'printf "stdout-before-exit\n"; printf "stderr-before-exit\n" >&2; sleep 5' \
            >"$stream_stdout" || stream_rc=$?
        printf '%s\n' "$stream_rc" >"$stream_done"
    ) &
    local stream_pid=$!
    local streamed=0
    local attempt
    for attempt in {1..40}; do
        if grep -qF "stdout-before-exit" "$stream_stdout" \
                && grep -qF "stderr-before-exit" "$tmpdir/guest_stderr" \
                && [[ ! -e "$stream_done" ]]; then
            streamed=1
            break
        fi
        sleep 0.1
    done
    local stream_status=0
    wait "$stream_pid" || stream_status=$?
    if [[ "$streamed" -eq 1 && "$stream_status" -eq 0 && -f "$stream_done" && "$(cat "$stream_done")" == 0 ]]; then
        pass "exec streams stdout and stderr before guest exit"
    else
        fail "exec streams stdout and stderr before guest exit" \
            "stdout: $(cat "$stream_stdout"); stderr: $(guest_stderr)"
    fi

    if output=$(printf 'must-not-reach-guest\n' | coop_exec cat); then
        if [[ -z "$output" ]]; then
            pass "exec closes stdin"
        else
            fail "exec closes stdin" "guest received: $output"
        fi
    else
        fail "exec closes stdin" "stderr: $(guest_stderr)"
    fi

    local runner rc
    for runner in coop_exec guest_exec; do
        rc=0
        "$runner" sh -c 'exit 42' || rc=$?
        if [[ $rc -eq 42 ]]; then
            pass "$runner preserves guest exit status"
        else
            fail "$runner preserves guest exit status" "expected 42, got $rc"
        fi
    done
}

test_claude_bin_path() {
    echo ""
    echo "=== Phase: claude binary path ==="

    # The Claude Code binary is installed at /home/ubuntu/.local/bin/claude.
    # Verify the full path is reachable via coop exec.
    if guest_exec test -x /home/ubuntu/.local/bin/claude; then
        pass "claude binary exists at CLAUDE_BIN path"
    else
        # Image was built with --no-agents or without profiles — skip
        skip "claude binary at CLAUDE_BIN path" "not installed in this image"
        return
    fi

    # Verify coop exec can invoke it by full path
    if coop_exec /home/ubuntu/.local/bin/claude --version >/dev/null; then
        pass "claude binary invocable via full path"
    else
        # --version may fail without auth, but any output means the binary ran
        skip "claude --version" "binary exists but --version returned non-zero (may need auth)"
    fi

    # Verify /usr/local/bin/claude symlink exists and points to the real binary
    local link_target
    if link_target=$(guest_exec readlink /usr/local/bin/claude); then
        if [[ "$link_target" == "/home/ubuntu/.local/bin/claude" ]]; then
            pass "claude symlink in /usr/local/bin"
        else
            fail "claude symlink in /usr/local/bin" "points to: $link_target"
        fi
    else
        fail "claude symlink in /usr/local/bin" "not found"
    fi

    # Verify ~/.local/bin is on PATH in a non-interactive SSH session — the
    # exact case `coop claude` and claude's Bash-tool subshells hit (issue
    # #248). `guest_exec` runs `coop shell -- cmd`, which sshs a bare remote
    # command (no login shell, no .profile), so this pins the fix in
    # /etc/environment rather than the old .profile/.bashrc appends.
    local guest_path
    if guest_path=$(guest_exec printenv PATH); then
        if [[ ":$guest_path:" == *":/home/ubuntu/.local/bin:"* ]]; then
            pass "~/.local/bin on PATH in non-interactive session"
        else
            fail "~/.local/bin on PATH in non-interactive session" "PATH=$guest_path"
        fi
    else
        fail "~/.local/bin on PATH in non-interactive session" "printenv PATH failed; stderr: $(guest_stderr)"
    fi

    # Verify claude-yolo shortcut exists and is executable
    if guest_exec test -x /usr/local/bin/claude-yolo; then
        pass "claude-yolo shortcut exists"
    else
        fail "claude-yolo shortcut exists" "stderr: $(guest_stderr)"
    fi

    # Verify claude-yolo passes --dangerously-skip-permissions
    local yolo_content
    if yolo_content=$(guest_exec cat /usr/local/bin/claude-yolo); then
        if echo "$yolo_content" | grep -q "dangerously-skip-permissions"; then
            pass "claude-yolo includes --dangerously-skip-permissions"
        else
            fail "claude-yolo includes --dangerously-skip-permissions" \
                "content: $yolo_content"
        fi
    else
        fail "claude-yolo includes --dangerously-skip-permissions" "cat failed"
    fi
}

test_grok_bin_path() {
    echo ""
    echo "=== Phase: grok binary path ==="

    if guest_exec test -x /home/ubuntu/.grok/bin/grok; then
        pass "grok binary exists at GROK_BIN path"
    else
        if [[ "$FULL" == 1 ]]; then
            fail "grok binary at GROK_BIN path" "missing after --full rebuilt the image"
        else
            skip "grok binary at GROK_BIN path" \
                "short mode may reuse a pre-Grok image; run --full to validate a rebuilt image"
        fi
        return
    fi

    local version
    if version=$(coop_exec /home/ubuntu/.grok/bin/grok version) \
        && [[ "$version" =~ ^([Gg]rok[[:space:]]+([Vv]ersion[[:space:]]+)?)?v?[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9._]+)?([[:space:]]+\([0-9a-fA-F]+\))?$ ]]; then
        pass "grok binary reports a version via full path"
    else
        fail "grok binary reports a version via full path" \
            "version invocation failed or returned no valid version"
    fi

    local link_target
    if link_target=$(guest_exec readlink /usr/local/bin/grok); then
        if [[ "$link_target" == "/home/ubuntu/.grok/bin/grok" ]]; then
            pass "grok symlink in /usr/local/bin"
        else
            fail "grok symlink in /usr/local/bin" "points to: $link_target"
        fi
    else
        fail "grok symlink in /usr/local/bin" "not found"
    fi

    local guest_path
    if guest_path=$(guest_exec printenv PATH); then
        if [[ ":$guest_path:" == *":/home/ubuntu/.grok/bin:"* ]]; then
            pass "~/.grok/bin on PATH in non-interactive session"
        else
            fail "~/.grok/bin on PATH in non-interactive session" "PATH=$guest_path"
        fi
    else
        fail "~/.grok/bin on PATH in non-interactive session" "printenv PATH failed; stderr: $(guest_stderr)"
    fi

    if guest_exec test -x /usr/local/bin/grok-yolo; then
        pass "grok-yolo shortcut exists"
    else
        fail "grok-yolo shortcut exists" "stderr: $(guest_stderr)"
    fi

    local yolo_content
    if yolo_content=$(guest_exec cat /usr/local/bin/grok-yolo); then
        if echo "$yolo_content" | grep -q "always-approve"; then
            pass "grok-yolo includes --always-approve"
        else
            fail "grok-yolo includes --always-approve" "content: $yolo_content"
        fi
    else
        fail "grok-yolo includes --always-approve" "cat failed"
    fi
}

test_grok_settings_merge() {
    echo ""
    echo "=== Phase: grok settings merge across restart ==="

    # Use a fixture host dir, not the developer's ~/.grok. The default
    # suite config disables that copy so a multi-gigabyte skills tree
    # cannot stall or fill the guest. Guest config.toml is the merge
    # base; host keys overlay except [plugins]; managed keys are forced;
    # a guest-only skills file survives the dest overlay;
    # trusted_folders.toml (not copied) keeps a guest /tmp entry.
    local grok_src="$tmpdir/grok-host-config"
    mkdir -p "$grok_src/skills"
    printf '%s\n' \
        '[ui]' 'vim_mode = true' 'permission_mode = "default"' '' \
        '[plugins]' 'sentinel = true' \
        > "$grok_src/config.toml"
    printf '%s\n' 'from-host' > "$grok_src/skills/host.md"

    local cfg_file="$tmpdir/grok-merge-coop.toml"
    cat > "$cfg_file" <<CFGEOF
[grok]
config_dir = "$grok_src"
CFGEOF

    local seed='mkdir -p ~/.grok/skills && printf "%s\n" '
    seed+='"[folders.\"/tmp\"]" "trusted = true" '
    seed+='> ~/.grok/trusted_folders.toml && printf "%s\n" '
    seed+='"[plugins]" "enabled = [\"guest-only-plugin\"]" '
    seed+='> ~/.grok/config.toml && printf "%s\n" '
    seed+='"guest-only" > ~/.grok/skills/guest-only.md'
    if coop_exec sh -c "$seed"; then
        pass "seed grok config and trust files"
    else
        fail "seed grok config and trust files" "stderr: $(guest_stderr)"
        return
    fi

    coop stop "$INSTANCE" || true
    if coop --config "$cfg_file" start "$INSTANCE"; then
        pass "restart for grok settings merge exits 0"
    else
        fail "restart for grok settings merge exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    local merged
    if ! merged=$(coop_exec sh -c 'cat ~/.grok/config.toml'); then
        fail "read merged config.toml after restart" "stderr: $(guest_stderr)"
        return
    fi

    if echo "$merged" | grep -q 'vim_mode = true'; then
        pass "non-managed grok ui key survives restart"
    else
        fail "non-managed grok ui key survives restart" "$merged"
    fi

    if echo "$merged" | grep -q 'always-approve'; then
        pass "managed grok permission_mode reapplied after restart"
    else
        fail "managed grok permission_mode reapplied after restart" "$merged"
    fi

    if echo "$merged" | grep -q sentinel; then
        fail "host [plugins] table dropped after restart" "$merged"
    else
        pass "host [plugins] table dropped after restart"
    fi

    if echo "$merged" | grep -q 'guest-only-plugin'; then
        pass "guest [plugins].enabled survives restart"
    else
        fail "guest [plugins].enabled survives restart" "$merged"
    fi

    if coop_exec sh -c 'test -f ~/.grok/skills/guest-only.md'; then
        pass "guest-only skills file survives dest overlay"
    else
        fail "guest-only skills file survives dest overlay" \
            "stderr: $(guest_stderr)"
    fi

    if coop_exec sh -c 'test -f ~/.grok/skills/host.md'; then
        pass "host skills file copied on restart"
    else
        fail "host skills file copied on restart" "stderr: $(guest_stderr)"
    fi

    local trust
    if ! trust=$(coop_exec sh -c 'cat ~/.grok/trusted_folders.toml'); then
        fail "read trusted_folders.toml after restart" "stderr: $(guest_stderr)"
        return
    fi

    if echo "$trust" | grep -q '/workspace'; then
        pass "/workspace recorded in trusted_folders.toml"
    else
        fail "/workspace recorded in trusted_folders.toml" "$trust"
    fi

    if echo "$trust" | grep -q '/tmp'; then
        pass "existing trusted folder survives restart"
    else
        fail "existing trusted folder survives restart" "$trust"
    fi
}

test_claude_settings_merge() {
    echo ""
    echo "=== Phase: claude settings merge across restart ==="

    # Seed settings.json with a sentinel enabledPlugins key plus a non-managed
    # permissions value. The bug this guards: write_managed_claude_settings used
    # to overwrite the whole file on every boot, wiping the plugin/marketplace
    # state Claude Code keeps here (it only installs on first boot, so nothing
    # re-adds it on restart). The fix merges instead, so arbitrary keys must
    # survive a real stop/start while managed permissions are still reapplied.
    # ~ is inside the single-quoted sh -c so the guest expands it, not the host.
    local seed='mkdir -p ~/.claude && printf "%s" '
    seed+='"{\"enabledPlugins\":{\"sentinel@m\":true},\"permissions\":{\"defaultMode\":\"default\"}}" '
    seed+='> ~/.claude/settings.json'
    if coop_exec sh -c "$seed"; then
        pass "seed settings.json with sentinel plugin"
    else
        fail "seed settings.json with sentinel plugin" "stderr: $(guest_stderr)"
        return
    fi

    # No --no-agents: the merge runs inside bootstrap_agents, which --no-agents
    # skips entirely. A restart runs it in BootMode::Restart, which re-merges
    # settings but does not reinstall plugins/marketplaces (those are gated to
    # FirstBoot), so this stays cheap and offline while exercising the real
    # guest round-trip the bug is about.
    coop stop "$INSTANCE" || true
    if coop start "$INSTANCE"; then
        pass "restart for settings merge exits 0"
    else
        fail "restart for settings merge exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    local merged
    if ! merged=$(coop_exec sh -c 'cat ~/.claude/settings.json'); then
        fail "read merged settings.json after restart" "stderr: $(guest_stderr)"
        return
    fi

    if echo "$merged" | grep -q 'sentinel@m'; then
        pass "enabledPlugins survives restart"
    else
        fail "enabledPlugins survives restart" "$merged"
    fi

    if echo "$merged" | grep -q 'bypassPermissions'; then
        pass "managed permissions reapplied after restart"
    else
        fail "managed permissions reapplied after restart" "$merged"
    fi
}

test_claude_onboarding_seed() {
    echo ""
    echo "=== Phase: claude onboarding seed (issue #365) ==="

    # Claude Code gates its onboarding wizard on hasCompletedOnboarding in
    # ~/.claude.json and ignores CLAUDE_CODE_OAUTH_TOKEN for that check, so coop
    # seeds the flag in seed_claude_onboarding (src/backend.rs). The seed is
    # gated on CLAUDE_CODE_OAUTH_TOKEN reaching the guest env and runs inside
    # bootstrap_agents on every boot (FirstBoot and Restart). This phase pins
    # the env gate and the restart path with the same real stop/start round-trip
    # the settings-merge phase above uses. No --no-agents: that skips
    # bootstrap_agents entirely, so the seed never runs.
    #
    # Order matters: --env persists into guest_env_state.json across restarts,
    # so the negative (no-token) case must run before the positive case adds the
    # token. The dummy token makes the throwaway `claude -p` call in
    # seed_claude_json fail/time out by design — the file is written from the
    # merge step regardless, so this phase asserts only on ~/.claude.json, never
    # on that command's exit status.

    # Negative env gate: restart without the token. The early return in
    # seed_claude_onboarding must make this a complete no-op — ~/.claude.json
    # must NOT be created, or credential-less guests would lose the interactive
    # login flow. Remove the file first: an earlier phase ran `claude --version`,
    # which can leave a ~/.claude.json behind, so the assertion must test "the
    # seed did not (re)create it" rather than "the file never existed."
    if ! coop_exec sh -c 'rm -f ~/.claude.json'; then
        fail "remove ~/.claude.json before negative case" "stderr: $(guest_stderr)"
        return
    fi

    coop stop "$INSTANCE" || true
    if coop start "$INSTANCE"; then
        pass "restart without token exits 0"
    else
        fail "restart without token exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    if coop_exec sh -c 'test ! -e ~/.claude.json'; then
        pass "~/.claude.json absent without CLAUDE_CODE_OAUTH_TOKEN"
    else
        fail "~/.claude.json absent without CLAUDE_CODE_OAUTH_TOKEN" \
            "file was seeded despite no token; stderr: $(guest_stderr)"
    fi

    # Positive env gate on BootMode::Restart: stop/start with the token
    # forwarded. bootstrap_agents runs seed_claude_onboarding, which seeds
    # ~/.claude.json with hasCompletedOnboarding: true.
    coop stop "$INSTANCE" || true
    if coop start "$INSTANCE" --env "CLAUDE_CODE_OAUTH_TOKEN=dummy-token-issue-365"; then
        pass "restart with token exits 0"
    else
        fail "restart with token exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    local seeded
    if ! seeded=$(coop_exec sh -c 'cat ~/.claude.json'); then
        fail "read ~/.claude.json after seeding" \
            "file missing after restart with token; stderr: $(guest_stderr)"
        return
    fi

    if echo "$seeded" | grep -q '"hasCompletedOnboarding":[[:space:]]*true'; then
        pass "~/.claude.json seeded with hasCompletedOnboarding: true"
    else
        fail "~/.claude.json seeded with hasCompletedOnboarding: true" "$seeded"
    fi
}

check_codex_code_mode_host() {
    if coop_exec bash -o pipefail -c '
        host=/usr/local/bin/codex-code-mode-host

        # Codex 0.172 speaks HTTP/2 over stdio. Require an ACK to our SETTINGS;
        # the initial server SETTINGS alone only proves that the host started.
        http2_output=$(printf "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\4\0\0\0\0\0" |
            timeout 10 "$host" --listen stdio 2>/dev/null | od -An -v -tu1) || exit $?
        bytes=($http2_output)
        offset=0 settings=0 acknowledged=0 count=${#bytes[@]}
        while (( offset + 9 <= count )); do
            length=$((bytes[offset] * 65536 + bytes[offset + 1] * 256 + bytes[offset + 2]))
            (( offset + 9 + length <= count )) || exit 1
            kind=${bytes[offset + 3]}
            flags=${bytes[offset + 4]}
            stream=$((bytes[offset + 5] + bytes[offset + 6] + bytes[offset + 7] + bytes[offset + 8]))
            offset=$((offset + 9))
            if (( kind == 4 && stream == 0 )); then
                if (( flags == 0 && length % 6 == 0 )); then
                    settings=1
                elif (( flags == 1 && length == 0 && settings == 1 )); then
                    acknowledged=1
                fi
            fi
            offset=$((offset + length))
        done
        (( offset == count && settings == 1 && acknowledged == 1 ))
    ' >/dev/null; then
        pass "Codex Code Mode host completes a stdio handshake"
        return
    fi

    # Older installed images use a length-prefixed JSON hello.
    if coop_exec bash -o pipefail -c '
        host=/usr/local/bin/codex-code-mode-host
        hello="{\"type\":\"connection/hello\",\"supportedVersions\":[1],\"requiredCapabilities\":[],\"optionalCapabilities\":[]}"
        if printf "\147\000\000\000%s" "$hello" |
            timeout 10 "$host" --listen stdio 2>/dev/null |
            dd bs=1 skip=4 status=none |
            grep -Eq "\"type\"[[:space:]]*:[[:space:]]*\"connection/ready\""; then
            exit 0
        fi
        exit 1
    ' >/dev/null; then
        pass "Codex Code Mode host completes a stdio handshake"
        return
    fi

    fail "Codex Code Mode host completes a stdio handshake" \
        "Neither HTTP/2 nor legacy handshake probe succeeded"
}

check_native_codex() {
    local guest_home launcher native_host version codex_path host_path
    guest_home=$(guest_exec printenv HOME)
    launcher="$guest_home/.local/bin/codex"
    native_host="$guest_home/.codex/packages/standalone/current/bin/codex-code-mode-host"

    if guest_exec test -x "$launcher" \
        && guest_exec test -L /usr/local/bin/codex \
        && guest_exec test /usr/local/bin/codex -ef "$launcher" \
        && guest_exec test -x "$native_host" \
        && guest_exec test -L /usr/local/bin/codex-code-mode-host \
        && guest_exec test /usr/local/bin/codex-code-mode-host -ef "$native_host" \
        && [[ "$(guest_exec sh -c 'command -v codex')" == "$launcher" ]]; then
        pass "Codex and its Code Mode host resolve through native-package compatibility links"
    else
        fail "Codex and its Code Mode host resolve through native-package compatibility links" \
            "expected launcher: $launcher; host: $native_host; stderr: $(guest_stderr)"
    fi

    if version=$(guest_exec /usr/local/bin/codex --version) \
        && [[ "$version" =~ ^codex-cli\ [0-9]+\.[0-9]+\.[0-9]+ ]]; then
        pass "Codex is executable through the compatibility link ($version)"
    else
        fail "Codex is executable through the compatibility link" \
            "output: $version; stderr: $(guest_stderr)"
    fi

    check_codex_code_mode_host

    codex_path=$(guest_exec readlink -f /usr/local/bin/codex)
    host_path=$(guest_exec readlink -f /usr/local/bin/codex-code-mode-host)
    if [[ "$(dirname "$codex_path")" == "$(dirname "$host_path")" ]]; then
        pass "Codex and its Code Mode host come from the same native release"
    else
        fail "Codex and its Code Mode host come from the same native release" \
            "codex=$codex_path host=$host_path"
    fi
}

test_codex_bin_path() {
    echo ""
    echo "=== Phase: codex binary path ==="

    if guest_exec test -x /usr/local/bin/codex; then
        pass "codex binary exists at /usr/local/bin/codex"
    else
        fail "codex binary exists at /usr/local/bin/codex" "stderr: $(guest_stderr)"
        return
    fi

    check_native_codex

    if coop_exec /usr/local/bin/codex --version >/dev/null; then
        pass "codex binary invocable via full path"
    else
        fail "codex binary invocable via full path" "stderr: $(guest_stderr)"
    fi

    if guest_exec test -x /usr/local/bin/codex-yolo; then
        pass "codex-yolo shortcut exists"
    else
        fail "codex-yolo shortcut exists" "stderr: $(guest_stderr)"
    fi

    local yolo_content
    if yolo_content=$(guest_exec cat /usr/local/bin/codex-yolo); then
        if echo "$yolo_content" | grep -q "dangerously-bypass-approvals-and-sandbox"; then
            pass "codex-yolo includes dangerous full-access flag"
        else
            fail "codex-yolo includes dangerous full-access flag" \
                "content: $yolo_content"
        fi
        if echo "$yolo_content" | grep -q "codex-account"; then
            pass "codex-yolo routes through the account wrapper"
        else
            fail "codex-yolo routes through the account wrapper" \
                "content: $yolo_content"
        fi
    else
        fail "codex-yolo includes dangerous full-access flag" "cat failed"
    fi
}

test_codex_account_auth_support() {
    echo ""
    echo "=== Phase: codex account-auth (Secret Service) support ==="

    if guest_exec test -x /usr/local/bin/codex-account; then
        pass "codex-account wrapper exists"
    else
        fail "codex-account wrapper exists" "stderr: $(guest_stderr)"
        return
    fi

    # The wrapper is written unconditionally by the provision script, so the
    # packages behind it are what actually need asserting.
    local tool
    for tool in dbus-run-session gnome-keyring-daemon secret-tool; do
        if guest_exec command -v "$tool"; then
            pass "guest Secret Service tool present: $tool"
        else
            fail "guest Secret Service tool present: $tool" "stderr: $(guest_stderr)"
        fi
    done

    # Give the probe an explicit managed config with no credential-store
    # setting. The wrapper checks $HOME/.codex/config.toml before consulting an
    # explicit $CODEX_HOME, so both locations must be isolated for this test.
    local account_probe_root="/tmp/coop-codex-account-probe"
    local account_probe_home="$account_probe_root/home"
    local account_probe_codex_home="$account_probe_root/codex-home"
    if ! guest_exec sh -c '
        set -eu
        rm -rf "$1"
        mkdir -p "$1/home/.codex" "$1/codex-home"
        : > "$1/home/.codex/config.toml"
        : > "$1/codex-home/config.toml"
    ' sh "$account_probe_root"; then
        fail "prepare codex-account probe config" "stderr: $(guest_stderr)"
        guest_exec rm -rf "$account_probe_root" || true
        return
    fi

    # Without keyring mode the wrapper must be a transparent passthrough: no
    # D-Bus session, keyring, or password prompt. A hang here would mean it
    # tried to unlock a keyring it should have skipped.
    local version
    if version=$(coop_exec env HOME="$account_probe_home" \
        CODEX_HOME="$account_probe_codex_home" \
        /usr/local/bin/codex-account --version); then
        pass "codex-account passes through to codex without keyring mode ($version)"
    else
        fail "codex-account passes through to codex without keyring mode" \
            "stderr: $(guest_stderr)"
    fi

    # Select keyring mode explicitly in the scratch CODEX_HOME while retaining
    # the isolated managed config. This is the only place the
    # `cli_auth_credentials_store` check, the D-Bus re-exec, the tool guards and
    # the TTY guard actually execute — the assertions above all run on the
    # passthrough branch.
    #
    # `coop exec` is not a TTY, so the wrapper must refuse rather than block on
    # a password prompt. A hang here is the failure this asserts against.
    if ! guest_exec sh -c 'printf "cli_auth_credentials_store = \"keyring\"\n" \
        > "$1/config.toml"' sh "$account_probe_codex_home"; then
        fail "prepare codex-account keyring probe config" \
            "stderr: $(guest_stderr)"
        guest_exec rm -rf "$account_probe_root" || true
        return
    fi

    # </dev/null so the TTY guard is deterministic: run interactively, stdin
    # could otherwise be a terminal and the wrapper would prompt and block.
    if coop_exec env HOME="$account_probe_home" \
        CODEX_HOME="$account_probe_codex_home" \
        /usr/local/bin/codex-account --version </dev/null; then
        fail "codex-account enters keyring mode from the guest config" \
            "expected a non-TTY refusal, but the wrapper passed through to codex"
    elif guest_stderr | grep -q "interactive TTY"; then
        pass "codex-account enters keyring mode and refuses a non-TTY session"
    else
        fail "codex-account enters keyring mode and refuses a non-TTY session" \
            "stderr: $(guest_stderr)"
    fi

    if ! guest_exec rm -rf "$account_probe_root"; then
        fail "clean up codex-account probe config" "stderr: $(guest_stderr)"
    fi
}

# The wrapper/package checks above use a scratch CODEX_HOME, but they do not
# prove that `[codex] auth = "chatgpt"` drives the real lifecycle wiring. This
# phase restarts the primary VM in account mode, checks the guest boundary, and
# restores the default configuration for all later phases.
test_codex_chatgpt_mode() {
    echo ""
    echo "=== Phase: configured Codex ChatGPT auth ==="

    local cfg_dir="$tmpdir/codex-chatgpt"
    local cfg_file="$cfg_dir/config.toml"
    local host_openai="sk-host-openai-chatgpt-sentinel-LEAK"
    local overlay_openai="sk-runtime-openai-chatgpt-sentinel-LEAK"
    mkdir -p "$cfg_dir"
    cat >"$cfg_file" <<'CFGEOF'
[claude]
github = "off"

[codex]
auth = "chatgpt"
CFGEOF

    chatgpt() {
        local rc=0
        HARNESS_OUT=$(OPENAI_API_KEY="$host_openai" \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return $rc
    }
    chatgpt_exec() {
        RUST_LOG=off OPENAI_API_KEY="$host_openai" \
            "$BINARY" --config "$cfg_file" exec "$INSTANCE" -- "$@" \
            2>"$tmpdir/guest_stderr"
    }

    # Seed the credential file that account mode promises never to stage. A
    # passing removal assertion therefore proves active cleanup, even on a host
    # that has no ~/.codex/auth.json of its own.
    if ! guest_exec sh -c 'mkdir -p ~/.codex && printf stale > ~/.codex/auth.json'; then
        fail "seed stale Codex auth.json" "stderr: $(guest_stderr)"
        return
    fi

    coop stop "$INSTANCE" || true
    if chatgpt start "$INSTANCE" --env "OPENAI_API_KEY=$overlay_openai" \
        --env "COOP_TEST_CHATGPT_PASSTHROUGH=kept"; then
        pass "start with codex auth=chatgpt exits 0"
    else
        fail "start with codex auth=chatgpt exits 0" "stderr: $HARNESS_ERR"
        coop start "$INSTANCE" || true
        return
    fi

    local codex_cfg
    if codex_cfg=$(chatgpt_exec cat ./.codex/config.toml) \
        && echo "$codex_cfg" | grep -q 'cli_auth_credentials_store = "keyring"'; then
        pass "chatgpt mode selects the guest keyring credential store"
    else
        fail "chatgpt mode selects the guest keyring credential store" \
            "config=$codex_cfg stderr: $(guest_stderr)"
    fi

    # coop manages only ~/.codex. A session-level CODEX_HOME must not bypass the
    # managed setting and let Codex write a plaintext refresh token into the
    # alternate directory (which could be inside /workspace and copied back to
    # the host). Give the alternate config the same first-line keyring marker
    # so its contents cannot bypass the guard.
    local alternate_codex_home="/tmp/coop-codex-home-bypass-probe"
    chatgpt_exec sh -c 'mkdir -p "$1" && printf "%s\n" \
        "cli_auth_credentials_store = \"keyring\"" > "$1/config.toml"' \
        sh "$alternate_codex_home"
    if chatgpt_exec env CODEX_HOME="$alternate_codex_home" \
        /usr/local/bin/codex-account --version; then
        fail "chatgpt mode rejects an unmanaged CODEX_HOME" \
            "wrapper honored CODEX_HOME instead of coop's managed config"
    elif guest_stderr | grep -q "unset CODEX_HOME"; then
        pass "chatgpt mode rejects an unmanaged CODEX_HOME"
    else
        fail "chatgpt mode rejects an unmanaged CODEX_HOME" \
            "stderr: $(guest_stderr)"
    fi
    chatgpt_exec rm -rf "$alternate_codex_home"

    # Positive witness for the supported path: the CODEX_HOME guard must not
    # reject a normal ChatGPT launch. This non-TTY call should get past that
    # guard and reach the existing keyring prompt check.
    if chatgpt_exec env -u CODEX_HOME \
        /usr/local/bin/codex-account --version </dev/null; then
        fail "chatgpt mode accepts an unset CODEX_HOME" \
            "expected the later non-TTY keyring refusal, but Codex ran"
    elif guest_stderr | grep -q "interactive TTY"; then
        pass "chatgpt mode accepts an unset CODEX_HOME"
    else
        fail "chatgpt mode accepts an unset CODEX_HOME" \
            "stderr: $(guest_stderr)"
    fi

    local guest_env
    guest_env=$(chatgpt_exec env || true)
    if echo "$guest_env" | grep -q '^OPENAI_API_KEY=' \
        || echo "$guest_env" | grep -qF "$host_openai" \
        || echo "$guest_env" | grep -qF "$overlay_openai"; then
        fail "chatgpt mode suppresses OPENAI_API_KEY" "raw host key reached the guest"
    else
        pass "chatgpt mode suppresses OPENAI_API_KEY"
    fi
    if echo "$guest_env" | grep -q '^COOP_TEST_CHATGPT_PASSTHROUGH=kept$'; then
        pass "chatgpt mode preserves non-secret runtime env"
    else
        fail "chatgpt mode preserves non-secret runtime env" \
            "positive-control env entry is missing"
    fi

    if chatgpt_exec test -e ./.codex/auth.json; then
        fail "chatgpt mode removes Codex auth.json" "stale auth.json remains in the guest"
    else
        pass "chatgpt mode removes Codex auth.json"
    fi

    chatgpt stop "$INSTANCE" || true
    if coop start "$INSTANCE"; then
        pass "restart after chatgpt-mode test restores default config"
    else
        fail "restart after chatgpt-mode test restores default config" \
            "stderr: $HARNESS_ERR"
    fi
}

test_codex_sandbox_bypass() {
    echo ""
    echo "=== Phase: codex sandbox bypass (issue #353) ==="

    # `coop codex` runs Codex unrestricted by prepending the global flag
    # `--dangerously-bypass-approvals-and-sandbox` (as `codex <flag> <args>`),
    # for parity with `coop claude`'s bypassPermissions. The VM is the isolation
    # boundary and Codex's own Linux sandbox does not work in the guest, so every
    # shell command Codex would otherwise run fails on sandbox setup.
    #
    # A full agentic run that actually spawns a sandboxed shell command needs model
    # credentials the CI guest doesn't have (Codex only reaches sandbox setup after
    # a model turn), so we can't drive a live tool call here. Instead we pin the
    # coop<->Codex contract: the installed Codex must accept that exact flag in the
    # global position coop uses. If a Codex release renames or moves it, this fails
    # loudly rather than silently re-enabling the broken sandbox.
    if coop_exec /usr/local/bin/codex --dangerously-bypass-approvals-and-sandbox \
        exec --help >/dev/null; then
        pass "codex accepts global --dangerously-bypass-approvals-and-sandbox flag"
    else
        fail "codex accepts global --dangerously-bypass-approvals-and-sandbox flag" \
            "stderr: $(guest_stderr)"
    fi
}

test_program_status() {
    echo ""
    echo "=== Phase: agent program status ==="

    if _timeout 90 python3 - "$BINARY" "$SUITE_CONFIG" "$INSTANCE" \
        2>"$tmpdir/program-status-stderr" <<'PYSTATUS'
import errno
import os
import pty
import sys

binary, config, instance = sys.argv[1:]
for agent, app, args, final in (
    ("claude", "claude-code", ["--help"], "done"),
    ("codex", "codex", ["--help"], "done"),
    ("grok", "grok-build", ["--help"], "done"),
    ("codex", "codex", ["--not-a-real-flag"], "error"),
):
    pid, master = pty.fork()
    if pid == 0:
        os.execv(binary, [binary, "--config", config, agent, instance, "--", *args])
    output = bytearray()
    try:
        while True:
            try:
                chunk = os.read(master, 4096)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            output.extend(chunk)
            if len(output) > 1_048_576:
                raise RuntimeError(f"{agent} produced too much output")
    finally:
        os.close(master)
    os.waitpid(pid, 0)
    start = f"\x1b]7501;state=working:app={app}\x1b\\".encode()
    end = f"\x1b]7501;state={final}:app={app}\x1b\\".encode()
    if start not in output or end not in output or output.index(start) >= output.index(end):
        raise AssertionError(f"{agent} {args}: missing or unordered OSC 7501 reports")
PYSTATUS
    then
        pass "Claude, Codex, and Grok report agent session status through a PTY"
    else
        fail "agent session status through a PTY" "$(cat "$tmpdir/program-status-stderr")"
    fi
}

seed_codex_update_config() {
    # shellcheck disable=SC2016 # Keep the config and its snapshot inside the guest.
    guest_exec sh -c '
        set -eu
        umask 077
        mkdir -p "$HOME/.codex"
        printf "\n[profiles.coop_update_test]\nmodel_reasoning_effort = \"low\"\n" \
            >> "$HOME/.codex/config.toml"
        cp "$HOME/.codex/config.toml" "$HOME/.codex/coop-update-config.expected"
    '
}

check_codex_config_preserved() {
    # shellcheck disable=SC2016 # Compare guest files without copying config to the host.
    if guest_exec sh -c 'cmp -s "$HOME/.codex/config.toml" "$HOME/.codex/coop-update-config.expected"'; then
        pass "$1 preserves Codex config"
    else
        fail "$1 preserves Codex config" "could not confirm unchanged config.toml; stderr: $(guest_stderr)"
    fi
}

check_codex_self_update() {
    local before="$1" after
    if ! guest_exec codex update </dev/null; then
        fail "guest user can run codex update without sudo" "stderr: $(guest_stderr)"
        return
    fi

    if after=$(guest_exec codex --version) \
        && [[ "$after" =~ ^codex-cli\ [0-9]+\.[0-9]+\.[0-9]+ ]] \
        && [[ "$after" != "$before" ]]; then
        pass "guest self-update changes the installed version ($before -> $after)"
    else
        fail "guest self-update changes the installed version" \
            "before: $before; after: $after; stderr: $(guest_stderr)"
    fi
}

# `coop agent update` refreshes the in-guest agent binaries (issue #402).
# `agent status` is cheap and network-tolerant (the Codex latest-version lookup
# degrades to "unknown" on failure, so the command still exits 0). The actual
# Codex reinstall downloads the release inside the guest, so it is gated behind
# --full.
test_agent_update() {
    echo ""
    echo "=== Phase: agent update ==="

    if coop agent status "$INSTANCE"; then
        if echo "$HARNESS_OUT" | grep -q "Claude Code" \
            && echo "$HARNESS_OUT" | grep -q "Codex" \
            && echo "$HARNESS_OUT" | grep -q "Grok Build"; then
            pass "agent status reports all agents"
        else
            fail "agent status reports all agents" "out: $HARNESS_OUT"
        fi
    else
        fail "agent status exits 0" "exit: $? stderr: $HARNESS_ERR"
    fi

    if [[ "$FULL" == "1" ]]; then
        if ! seed_codex_update_config; then
            fail "prepare Codex config before update" "stderr: $(guest_stderr)"
            return
        fi

        if coop agent update "$INSTANCE" --agent codex; then
            pass "agent update --agent codex exits 0"
        else
            fail "agent update --agent codex exits 0" "exit: $? stderr: $HARNESS_ERR"
        fi

        # The reinstall must leave an executable, correctly versioned binary.
        local ver
        if ver=$(guest_exec /usr/local/bin/codex --version) \
            && [[ "$ver" =~ [0-9]+\.[0-9]+\.[0-9]+ ]]; then
            pass "codex is executable and versioned after update ($ver)"
        else
            fail "codex is executable and versioned after update" \
                "got: $ver stderr: $(guest_stderr)"
        fi

        check_native_codex
        check_codex_config_preserved "host update"

        # Seed a release that supports native self-update. Starting from latest
        # would only exercise the up-to-date path, allowing a no-op to pass.
        local older_version="0.153.0" before
        # shellcheck disable=SC2016 # Installer cleanup runs inside the guest.
        if guest_exec sh -c '
            set -eu
            installer=$(mktemp)
            trap '\''rm -f "$installer"'\'' EXIT
            curl -fsSL --retry 3 --retry-all-errors \
                -o "$installer" https://chatgpt.com/codex/install.sh
            CODEX_NON_INTERACTIVE=1 sh "$installer" --release "$1"
        ' sh "$older_version" \
            && before=$(guest_exec codex --version) \
            && [[ "$before" == "codex-cli $older_version" ]] \
            && [[ "$before" != "$ver" ]]; then
            pass "seed an older native Codex release ($before)"
            check_codex_config_preserved "older-release installation"
            check_codex_self_update "$before"
            check_native_codex
            check_codex_config_preserved "direct update"
        else
            fail "seed an older native Codex release" \
                "expected: codex-cli $older_version; latest: $ver; stderr: $(guest_stderr)"
        fi

        # shellcheck disable=SC2016 # Expand HOME in the guest.
        guest_exec sh -c 'rm -f "$HOME/.codex/coop-update-config.expected"'
    else
        skip "agent update --agent codex" "use --full; downloads the release in-guest"
    fi
}

# `coop agent status` requires a running VM; against a stopped instance it must
# fail with the shared "not running" guidance and a non-zero exit (issue #402).
test_agent_status_stopped() {
    echo ""
    echo "=== Phase: agent status (stopped instance) ==="

    if coop_fails agent status "$INSTANCE"; then
        if echo "$HARNESS_ERR" | grep -qi "not running"; then
            pass "agent status on a stopped instance fails with 'not running'"
        else
            fail "agent status on a stopped instance fails with 'not running'" \
                "stderr: $HARNESS_ERR"
        fi
    else
        fail "agent status on a stopped instance exits non-zero" "out: $HARNESS_OUT"
    fi
}

test_github_token_forwarding() {
    echo ""
    echo "=== Phase: github token forwarding ==="

    # Check the config's github auth strategy to determine expected behavior.
    # `github` may be a plain string ("auto" / "env" / "off" / "pat") or a
    # table — collapse the table form to its `mode` field.
    local github_setting
    local cfg_path="${HOME}/.coop/config.toml"
    github_setting=$(python3 -c "
import sys
try:
    import tomllib
except ImportError:
    import tomli as tomllib
try:
    with open('$cfg_path', 'rb') as f:
        cfg = tomllib.load(f)
    raw = cfg.get('github', 'off')
    if isinstance(raw, dict):
        raw = raw.get('mode', 'off')
    print(raw)
except Exception:
    print('off')
" 2>/dev/null || echo "off")

    local token_out
    token_out=$(env GITHUB_TOKEN=test-leak-token RUST_LOG=off \
        "$BINARY" exec "$INSTANCE" -- printenv GITHUB_TOKEN 2>/dev/null) || true

    if [[ "$github_setting" == "auto" || "$github_setting" == "env" ]]; then
        # Token should be forwarded
        if [[ "$token_out" == *"test-leak-token"* ]]; then
            pass "GITHUB_TOKEN forwarded to guest (github: $github_setting)"
        else
            fail "GITHUB_TOKEN forwarded to guest (github: $github_setting)" "got: ${token_out:-empty}"
        fi
    else
        # Token should NOT be forwarded (off / pat / unset)
        if [[ -z "$token_out" || "$token_out" != *"test-leak-token"* ]]; then
            pass "GITHUB_TOKEN not forwarded to guest (github: $github_setting)"
        else
            fail "GITHUB_TOKEN not forwarded to guest (github: $github_setting)" "got: $token_out"
        fi
    fi
}

# Verify that a matching origin cannot authorize a PAT, while a VM binding
# selects an entry independently of origin mutations and survives restart.
test_github_pat_forwarding() {
    echo ""
    echo "=== Phase: github pat-mode token forwarding ==="

    local pat_instance="${INSTANCE}-pat"
    local token_file="$tmpdir/pat-token.txt"
    local cfg_file="$tmpdir/coop-pat.toml"
    local repo_url="https://github.com/trailofbits/coop.git"
    local repo_slug="trailofbits/coop"
    local sentinel="github_pat_test_FORWARDED_OK"

    # File-backend secret store: a 0600 file the wizard would have written.
    printf '%s' "$sentinel" > "$token_file"
    chmod 0600 "$token_file"

    # Config inherits the default data_dir + golden image. github =/= pat
    # mode is the only override.
    cat > "$cfg_file" <<CFGEOF
[github]
mode = "pat"

[github.pat."$repo_slug"]
token = "cmd:cat $token_file"
CFGEOF

    # Step 1: `coop validate` must parse pat-mode and report the entry.
    if env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" validate \
            >"$tmpdir/pat-validate.out" 2>&1; then
        if grep -q "github.pat.\"$repo_slug\": ok" "$tmpdir/pat-validate.out"; then
            pass "pat: validate reports the configured entry"
        else
            fail "pat: validate reports the configured entry" \
                "validate output: $(cat "$tmpdir/pat-validate.out")"
        fi
    else
        fail "pat: validate succeeds with a [github.pat] entry" \
            "$(cat "$tmpdir/pat-validate.out")"
    fi

    # Step 2: `coop github status` must list the entry without resolving it
    # (no --probe).
    if env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" github status \
            >"$tmpdir/pat-status.out" 2>&1; then
        if grep -q "$repo_slug" "$tmpdir/pat-status.out"; then
            pass "pat: github status lists the entry"
        else
            fail "pat: github status lists the entry" \
                "status output: $(cat "$tmpdir/pat-status.out")"
        fi
    else
        fail "pat: github status runs cleanly" "$(cat "$tmpdir/pat-status.out")"
    fi

    # Step 3: a matching origin remains only a suggestion. The post-start
    # witness exercises the first credential-bearing session, and exec checks
    # a later one. A live mount lets Lima mutate the host origin from inside
    # the guest; Firecracker's copy transport is tested with a host edit.
    local ws_dir="$tmpdir/pat-workspace"
    mkdir -p "$ws_dir"
    (
        cd "$ws_dir" && \
        git init --quiet --initial-branch=main && \
        git -c user.email=ci@test -c user.name=CI commit --allow-empty --quiet -m "init" && \
        git remote add origin "$repo_url"
    ) || {
        fail "pat: set up forged-origin workspace" "git init/remote failed"
        return
    }

    if env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" up \
            "$ws_dir" \
            --mount \
            --name "$pat_instance" \
            --no-agents \
            --no-prompt \
            --post-start 'printf "%s" "${GITHUB_TOKEN:-absent}" > /tmp/pat-unbound-first-boot' \
            >"$tmpdir/pat-start.out" 2>&1; then
        STARTED_INSTANCES+=("$pat_instance")
        pass "pat: up with workspace whose origin matches the configured slug"
    else
        fail "pat: up with workspace whose origin matches the configured slug" \
            "$(cat "$tmpdir/pat-start.out")"
        env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" destroy "$pat_instance" 2>/dev/null || true
        return
    fi

    local pat_token_out
    pat_token_out=$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY RUST_LOG=off \
        "$BINARY" --config "$cfg_file" exec "$pat_instance" -- printenv GITHUB_TOKEN 2>/dev/null) || true
    if [[ "$pat_token_out" == "" ]] && \
        [[ "$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" exec "$pat_instance" -- cat /tmp/pat-unbound-first-boot 2>/dev/null)" == absent ]]; then
        pass "pat: matching origin does not authorize first boot or exec"
    else
        fail "pat: matching origin does not authorize first boot or exec" "unexpected token"
    fi

    # Select a different existing entry, independent of the workspace origin.
    cat >> "$cfg_file" <<CFGEOF

[github.pat."myorg/assigned"]
token = "cmd:cat $tmpdir/assigned-pat.txt"
CFGEOF
    printf '%s' 'github_pat_ASSIGNED' > "$tmpdir/assigned-pat.txt"
    chmod 0600 "$tmpdir/assigned-pat.txt"
    pat_cmd() {
        env GITHUB_TOKEN=github_pat_HOST GH_TOKEN=github_pat_OTHER_HOST \
            "$BINARY" --config "$cfg_file" "$@"
    }
    if pat_cmd stop "$pat_instance" &&
        pat_cmd github assign-pat --vm "$pat_instance" --repo myorg/assigned &&
        pat_cmd start "$pat_instance" --no-agents --no-prompt \
            --post-start 'printf "%s" "$GITHUB_TOKEN" > /tmp/pat-at-boot'; then
        pat_token_out=$(pat_cmd exec "$pat_instance" -- cat /tmp/pat-at-boot) || pat_token_out=failed
        if [[ "$pat_token_out" == github_pat_ASSIGNED ]]; then
            pass "pat: startup session receives assigned credential"
        else
            fail "pat: startup session receives assigned credential"
        fi
        pass "pat: assign existing entry while stopped and restart"
    else
        fail "pat: assign existing entry while stopped and restart"
    fi
    local changed_origin="https://github.com/other/changed.git"
    if [[ "$(uname -s)" == Darwin ]]; then
        if pat_cmd exec "$pat_instance" -- git -C /workspace remote set-url origin "$changed_origin" &&
            [[ "$(git -C "$ws_dir" remote get-url origin)" == "$changed_origin" ]]; then
            pass "pat: guest changed mounted host origin"
        else
            fail "pat: guest changed mounted host origin"
        fi
    else
        git -C "$ws_dir" remote set-url origin "$changed_origin"
    fi
    pat_token_out=$(pat_cmd exec "$pat_instance" -- sh -c 'printf "%s" "${GITHUB_TOKEN:-absent}"') || pat_token_out=failed
    if [[ "$pat_token_out" == github_pat_ASSIGNED ]]; then
        pass "pat: origin change cannot switch bound entry"
    else
        fail "pat: origin change cannot switch bound entry" "unexpected selection"
    fi
    local stage expected
    for stage in assigned parent-workspace rotated unassigned; do
        expected=github_pat_ASSIGNED
        case "$stage" in
            parent-workspace)
                # Remove only the fixture's root repo; child repositories remain.
                mkdir -p "$ws_dir/frontend" "$ws_dir/backend"
                mv "$ws_dir/.git" "$ws_dir/frontend/.git"
                git -C "$ws_dir/backend" init --quiet
                ;;
            rotated)
                expected=github_pat_ROTATED
                printf '%s' "$expected" > "$tmpdir/assigned-pat.txt"
                ;;
            unassigned)
                expected=absent
                pat_cmd github unassign-pat --vm "$pat_instance" || fail "pat: unassign"
                ;;
        esac
        pat_token_out=$(pat_cmd exec "$pat_instance" -- sh -c 'printf "%s" "${GITHUB_TOKEN:-absent}"') || pat_token_out=failed
        if [[ "$pat_token_out" == "$expected" ]]; then
            pass "pat: $stage selects expected credential"
        else
            fail "pat: $stage selects expected credential" "unexpected selection"
        fi
    done
    # Observe the boot session itself: a later exec would resolve again.
    pat_cmd github assign-pat --vm "$pat_instance" --repo myorg/assigned || fail "pat: reassign"
    if pat_cmd stop "$pat_instance" && pat_cmd start "$pat_instance" --no-github --no-agents \
        --post-start 'printf "%s" "${GITHUB_TOKEN:-absent}" > /tmp/pat-opt-out'; then
        pat_token_out=$(pat_cmd exec "$pat_instance" -- cat /tmp/pat-opt-out) || pat_token_out=failed
        if [[ "$pat_token_out" == absent ]]; then
            pass "pat: no-github suppresses saved assignment at boot"
        else
            fail "pat: no-github suppresses saved assignment at boot"
        fi
    else
        fail "pat: no-github restart"
    fi
    # Restore/reprovision must preserve the association across a disk replacement.
    # Configure a post_start witness because reprovision has no CLI override.
    {
        cat <<'CFGEOF'
post_start = 'printf %s "$GITHUB_TOKEN" > /tmp/pat-at-boot'
CFGEOF
        cat "$cfg_file"
    } > "$tmpdir/pat-reprovision.toml"
    cp "$tmpdir/pat-reprovision.toml" "$cfg_file"
    if pat_cmd restore "$pat_instance" --reprovision --no-agents --no-prompt -y; then
        pat_token_out=$(pat_cmd exec "$pat_instance" -- cat /tmp/pat-at-boot) || pat_token_out=failed
        if [[ "$pat_token_out" == github_pat_ROTATED ]]; then
            pass "pat: reprovision preserves assignment"
        else
            fail "pat: reprovision preserves assignment"
        fi
    else
        fail "pat: assigned reprovision"
    fi

    # Cleanup.
    env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" destroy "$pat_instance" 2>/dev/null || true
}

# Capture the boot session in post_start: a later `exec printenv` resolves
# credentials again and would not test the invocation-only boot override.
test_no_github() {
    echo ""
    echo "=== Phase: --no-github invocation override ==="

    local inst_name="${INSTANCE}-no-gh"
    local cfg_file="$tmpdir/no-github.toml"
    local ws_dir="$tmpdir/no-github-workspace"
    local observe_cfg="$tmpdir/no-github-observe.toml"
    printf 'github = "off"\n' > "$observe_cfg"
    mkdir -p "$ws_dir"
    if ! (cd "$ws_dir" && git init --quiet &&
        git remote add origin https://github.com/trailofbits/coop.git); then
        fail "no-github: create workspace with matching PAT origin"
        return
    fi

    ng() {
        local rc=0
        HARNESS_OUT=$(env -u CLAUDE_CODE_OAUTH_TOKEN \
            GITHUB_TOKEN=coop-test-github ANTHROPIC_API_KEY=coop-test-claude \
            OPENAI_API_KEY=coop-test-codex \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return "$rc"
    }

    STARTED_INSTANCES+=("$inst_name")
    local stage expected probe
    local boot_args=()
    for stage in fresh-up plain-start flagged-start pat-up; do
        cat > "$cfg_file" <<'CFGEOF'
github = "env"
[claude]
config_dir = false
[codex]
config_dir = false
CFGEOF
        expected=absent
        case "$stage" in
            fresh-up)
                boot_args=(up "$ws_dir" --name "$inst_name" --no-github)
                ;;
            plain-start)
                boot_args=(start "$inst_name")
                expected=coop-test-github
                ;;
            flagged-start)
                boot_args=(start "$inst_name" --no-github)
                ;;
            pat-up)
                cat > "$cfg_file" <<'CFGEOF'
[github]
mode = "pat"
[github.pat."trailofbits/coop"]
token = "cmd:exit 42"
[claude]
config_dir = false
[codex]
config_dir = false
CFGEOF
                boot_args=(up "$ws_dir" --no-github)
                ;;
        esac
        cp "$cfg_file" "$cfg_file.before"
        # Each boot writes its own stage name, so a stale probe cannot pass.
        local hook="umask 077; printf '%s\\n' '$stage'"
        hook+=' "${GITHUB_TOKEN-absent}" "$ANTHROPIC_API_KEY" "$OPENAI_API_KEY" > ~/.coop-no-github-probe'
        if ! ng "${boot_args[@]}" --post-start "$hook"; then
            fail "no-github: $stage boots" "$HARNESS_ERR"
            break
        fi
        if HARNESS_OUT=$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY -u OPENAI_API_KEY \
            -u CLAUDE_CODE_OAUTH_TOKEN "$BINARY" --config "$observe_cfg" \
            exec "$inst_name" -- cat .coop-no-github-probe 2>"$tmpdir/stderr"); then
            probe=$(printf '%s\n' "$stage" "$expected" coop-test-claude coop-test-codex)
            if [[ "$HARNESS_OUT" == "$probe" ]]; then
                pass "no-github: $stage captures expected GitHub and model credentials"
            else
                fail "no-github: $stage captures expected GitHub and model credentials"
            fi
        else
            fail "no-github: $stage reads boot-session probe" "$(cat "$tmpdir/stderr")"
        fi
        if cmp -s "$cfg_file" "$cfg_file.before"; then
            pass "no-github: $stage leaves config unchanged"
        else
            fail "no-github: $stage leaves config unchanged"
        fi
        if [[ "$stage" == fresh-up ]]; then
            if ng up "$ws_dir" --no-github; then
                fail "no-github: running up rejects the override"
            elif [[ "$HARNESS_ERR" == *"already running"* && "$HARNESS_ERR" == *"--no-github"* ]]; then
                pass "no-github: running up rejects the override"
            else
                fail "no-github: running up rejects the override" "$HARNESS_ERR"
            fi
        fi
        if ! ng stop "$inst_name"; then
            fail "no-github: $stage stops" "$HARNESS_ERR"
            break
        fi
    done
    if ng destroy "$inst_name"; then
        untrack_instance "$inst_name"
    else
        fail "no-github: destroy test instance" "$HARNESS_ERR"
    fi
}

test_term_handling() {
    echo ""
    echo "=== Phase: TERM handling ==="

    # Modern terminals (Ghostty, Kitty) set TERM values that don't exist
    # in a stock Ubuntu install. The guest_term() function in ssh.rs remaps
    # unknown TERM values to xterm-256color for interactive sessions
    # (coop shell, coop claude). Non-interactive SSH (-- cmd) doesn't
    # allocate a PTY, so TERM doesn't matter there.
    #
    # This test verifies:
    # 1. Non-interactive SSH works when host has an exotic TERM
    # 2. The coop binary doesn't crash or reject exotic TERM values
    local output
    if output=$(env TERM=xterm-ghostty RUST_LOG=off \
        "$BINARY" shell "$INSTANCE" -- echo term-ok 2>/dev/null); then
        if echo "$output" | grep -q "term-ok"; then
            pass "SSH works with TERM=xterm-ghostty"
        else
            fail "SSH works with TERM=xterm-ghostty" "unexpected output: $output"
        fi
    else
        fail "SSH works with TERM=xterm-ghostty" "command failed"
    fi
}

test_guest_environment() {
    echo ""
    echo "=== Phase: guest environment ==="

    # Check user is 'ubuntu' (both backends reuse the base image's ubuntu user)
    local whoami_out
    if whoami_out=$(guest_exec whoami); then
        if [[ "$whoami_out" == "ubuntu" ]]; then
            pass "guest user is 'ubuntu'"
        else
            fail "guest user is 'ubuntu'" "got: $whoami_out"
        fi
    else
        fail "guest user is 'ubuntu'" "ssh failed; stderr: $(guest_stderr)"
    fi

    # Check /workspace exists
    if guest_exec test -d /workspace; then
        pass "/workspace directory exists"
    else
        fail "/workspace directory exists" "stderr: $(guest_stderr)"
    fi

    # Check /workspace is owned by ubuntu
    local ws_owner
    if ws_owner=$(guest_exec stat -c '%U' /workspace); then
        if [[ "$ws_owner" == "ubuntu" ]]; then
            pass "/workspace owned by ubuntu"
        else
            fail "/workspace owned by ubuntu" "owner: $ws_owner"
        fi
    else
        fail "/workspace owned by ubuntu" "stat failed"
    fi

    # Check basic tools
    local tool
    for tool in git curl wget jq rsync unzip zip file less; do
        if guest_exec which "$tool" >/dev/null; then
            pass "$tool is installed"
        else
            fail "$tool is installed" "stderr: $(guest_stderr)"
        fi
    done

    # Check home directory
    local home
    if home=$(guest_exec printenv HOME); then
        if [[ "$home" == "/home/ubuntu" ]]; then
            pass "HOME is /home/ubuntu"
        else
            fail "HOME is /home/ubuntu" "got: $home"
        fi
    else
        fail "HOME is /home/ubuntu" "printenv failed"
    fi

    # Verify `--env` from test_start landed in the guest process env.
    local guest_env_val
    if guest_env_val=$(guest_exec printenv COOP_TEST_GUEST_ENV); then
        if [[ "$guest_env_val" == "hello-from-cli" ]]; then
            pass "guest_env from --env reaches the guest"
        else
            fail "guest_env from --env reaches the guest" "got: $guest_env_val"
        fi
    else
        fail "guest_env from --env reaches the guest" "printenv failed; stderr: $(guest_stderr)"
    fi
}

test_sudo() {
    echo ""
    echo "=== Phase: sudo ==="

    # Sudo should work without a password
    local sudo_out
    if sudo_out=$(guest_exec sudo whoami); then
        if [[ "$sudo_out" == "root" ]]; then
            pass "sudo works without password"
        else
            fail "sudo works without password" "got: $sudo_out"
        fi
    else
        fail "sudo works without password" "sudo command failed; stderr: $(guest_stderr)"
    fi

    # Sudo should be able to write to root-owned locations
    if guest_exec sudo touch /root/test-sudo-write; then
        pass "sudo can write to /root"
        guest_exec sudo rm -f /root/test-sudo-write || true
    else
        fail "sudo can write to /root" "stderr: $(guest_stderr)"
    fi

    # Firecracker only: coop renames the guest there. Lima configures its own
    # guest hostname, so a Lima guest's self-resolution is Lima's business.
    if [[ "$(uname -s)" != "Darwin" ]]; then
        local guest_host
        guest_host=$(guest_exec hostname) || guest_host=""
        # Assert the answer comes from the hosts entry coop wrote: getent also
        # consults DNS, which could resolve the bare name without one.
        if [[ -n "$guest_host" ]] &&
            guest_exec getent hosts "$guest_host" | grep -q '^127\.0\.1\.1'; then
            pass "guest hostname resolves via /etc/hosts ($guest_host)"
        else
            fail "guest hostname resolves via /etc/hosts" \
                "hostname='$guest_host'; stderr: $(guest_stderr)"
        fi

        if guest_exec sudo -n true; then
            local sudo_err
            sudo_err=$(guest_stderr)
            if echo "$sudo_err" | grep -qi "unable to resolve host"; then
                fail "sudo emits no resolver warning" "stderr: $sudo_err"
            else
                pass "sudo emits no resolver warning"
            fi
        else
            fail "sudo emits no resolver warning" "sudo -n failed; stderr: $(guest_stderr)"
        fi
    else
        skip "guest hostname resolves via /etc/hosts" "Lima owns guest hostname config"
        skip "sudo emits no resolver warning" "Lima owns guest hostname config"
    fi
}

test_network() {
    echo ""
    echo "=== Phase: network connectivity ==="

    # DNS resolution
    if guest_exec nslookup github.com >/dev/null || \
       guest_exec host github.com >/dev/null || \
       guest_exec getent hosts github.com >/dev/null; then
        pass "DNS resolution works"
    else
        fail "DNS resolution works" "all resolution methods failed; stderr: $(guest_stderr)"
    fi

    if [[ "$(uname -s)" == Linux ]]; then
        # shellcheck disable=SC2016 # Expand readlink inside the guest.
        if guest_exec sh -c '[ "$(readlink /etc/systemd/system/fcnet.service)" = /dev/null ]'; then
            pass "inherited fcnet service is masked"
        else
            fail "inherited fcnet service is masked" "the base image must not assign competing /30 addresses"
        fi
        local addresses expected_ip
        expected_ip=$(guest_ip_of "$INSTANCE") || expected_ip=""
        addresses=$(guest_exec sh -c "ip -4 -o addr show dev eth0 | awk '{print \$4}'") || addresses=""
        if [[ -n "$expected_ip" && "$addresses" == "$expected_ip/24" ]]; then
            pass "guest has exactly its configured /24 address"
        else
            fail "guest has exactly its configured /24 address" "addresses: $addresses"
        fi
    fi

    # Retry transient HTTP failures, but keep persistent failures fatal and bounded.
    local http_code rc
    if http_code=$(guest_exec curl -sS --fail -o /dev/null -w '%{http_code}' \
        --max-time 10 --retry 2 --retry-delay 1 --retry-max-time 30 https://api.github.com); then
        if [[ "$http_code" =~ ^[23] ]]; then
            pass "HTTPS connectivity works (HTTP $http_code)"
        else
            fail "HTTPS connectivity works" "HTTP $http_code"
        fi
    else
        rc=$?
        fail "HTTPS connectivity works" "curl/transport exit $rc; HTTP $http_code; stderr: $(guest_stderr)"
    fi
}

test_docker() {
    echo ""
    echo "=== Phase: docker ==="

    if guest_exec docker info >/dev/null; then
        pass "docker daemon is running"
    else
        fail "docker daemon is running" "stderr: $(guest_stderr)"
        return
    fi

    # User should be in docker group (no sudo needed)
    local groups_out
    if groups_out=$(guest_exec groups); then
        if echo "$groups_out" | grep -q "docker"; then
            pass "ubuntu user in docker group"
        else
            fail "ubuntu user in docker group" "groups: $groups_out"
        fi
    else
        fail "ubuntu user in docker group" "groups command failed; stderr: $(guest_stderr)"
    fi

    local docker_out
    if docker_out=$(guest_exec docker run --rm hello-world); then
        if echo "$docker_out" | grep -q "Hello from Docker"; then
            pass "docker run hello-world works"
        else
            fail "docker run hello-world works" "unexpected stdout: $docker_out"
        fi
    else
        fail "docker run hello-world works" "docker run failed; stderr: $(guest_stderr)"
    fi

    # Docker port mapping (verifies bridge networking + iptables)
    local port_test_ok=false
    if guest_exec docker run -d --name port-test -p 8080:80 nginx:alpine >/dev/null; then
        # Give nginx a moment to start
        sleep 2
        local port_out
        if port_out=$(guest_exec curl -s --max-time 5 http://localhost:8080); then
            if echo "$port_out" | grep -qi "nginx\|welcome"; then
                pass "docker port mapping works"
                port_test_ok=true
            fi
        fi
        if ! $port_test_ok; then
            fail "docker port mapping works" "curl to mapped port failed; stderr: $(guest_stderr)"
        fi
        guest_exec docker rm -f port-test >/dev/null || true
    else
        fail "docker port mapping works" "failed to start nginx container; stderr: $(guest_stderr)"
    fi
}

test_logs() {
    echo ""
    echo "=== Phase: logs ==="

    if coop logs "$INSTANCE"; then
        pass "logs exits 0"
    else
        # Some backends may not support logs for all states
        fail "logs exits 0" "exit code: $?"
        return
    fi

    # Logs should contain something (boot messages, kernel output, etc.)
    if [[ "$(uname -s)" == Linux && -z "$HARNESS_OUT" ]]; then
        fail "jailed Firecracker journal produces log output" "stdout was empty"
    elif [[ -n "$HARNESS_OUT" ]]; then
        pass "logs produces output"
    else
        # Lima logs go to stderr, so check both
        if [[ -n "$HARNESS_ERR" ]]; then
            pass "logs produces output (stderr)"
        else
            fail "logs produces output" "both stdout and stderr empty"
        fi
    fi
}

test_profiles() {
    echo ""
    echo "=== Phase: profiles ==="

    if [[ -z "$PROFILES" ]]; then
        skip "profile verification" "no profiles specified"
        return
    fi

    # Split comma-separated profiles
    local IFS=','
    local profiles_arr
    read -ra profiles_arr <<< "$PROFILES"

    for profile in "${profiles_arr[@]}"; do
        case "$profile" in
            python)
                if guest_exec python3 --version >/dev/null; then
                    pass "python3 installed (profile: python)"
                else
                    fail "python3 installed (profile: python)" "stderr: $(guest_stderr)"
                fi
                ;;
            node)
                if guest_exec node --version >/dev/null; then
                    pass "node installed (profile: node)"
                else
                    fail "node installed (profile: node)" "stderr: $(guest_stderr)"
                fi
                ;;
            rust)
                # Rust is installed for the ubuntu user via rustup
                if guest_exec rustc --version >/dev/null; then
                    pass "rustc installed (profile: rust)"
                else
                    fail "rustc installed (profile: rust)" "stderr: $(guest_stderr)"
                fi
                ;;
            go)
                if guest_exec go version >/dev/null; then
                    pass "go installed (profile: go)"
                else
                    fail "go installed (profile: go)" "stderr: $(guest_stderr)"
                fi
                ;;
            c)
                if guest_exec clang --version >/dev/null; then
                    pass "clang installed (profile: c)"
                else
                    fail "clang installed (profile: c)" "stderr: $(guest_stderr)"
                fi
                ;;
            fuzz)
                if guest_exec which afl-fuzz >/dev/null; then
                    pass "afl-fuzz installed (profile: fuzz)"
                else
                    fail "afl-fuzz installed (profile: fuzz)" "stderr: $(guest_stderr)"
                fi
                ;;
            *)
                skip "profile: $profile" "no verification defined"
                ;;
        esac
    done
}

# ── Guest fingerprint (cross-platform parity) ────────────────

test_guest_fingerprint() {
    echo ""
    echo "=== Phase: guest fingerprint ==="

    local fp="$tmpdir/fingerprint.txt"
    : > "$fp"

    local val

    # OS release
    val=$(guest_exec lsb_release -ds) || val="unknown"
    echo "os=$val" >> "$fp"

    # Architecture
    val=$(guest_exec uname -m) || val="unknown"
    echo "arch=$val" >> "$fp"

    # User and groups
    val=$(guest_exec id) || val="unknown"
    echo "id=$val" >> "$fp"

    # Base tool versions
    local tool
    for tool in git curl docker node python3 rustc go; do
        val=$(guest_exec "$tool" --version | head -1) || val="not installed"
        echo "${tool}=$val" >> "$fp"
    done

    # Docker info: storage driver and iptables mode
    val=$(guest_exec docker info --format '{{.Driver}}') || val="unknown"
    echo "docker_storage=$val" >> "$fp"

    # DNS resolver
    if guest_exec test -f /etc/resolv.conf; then
        val=$(guest_exec grep -m1 '^nameserver' /etc/resolv.conf) || val="none"
    else
        val="no resolv.conf"
    fi
    echo "dns=$val" >> "$fp"

    # Directory layout
    for dir in /workspace /home/ubuntu /home/ubuntu/.ssh; do
        if guest_exec test -d "$dir"; then
            local owner
            owner=$(guest_exec stat -c '%U:%G' "$dir") || owner="unknown"
            echo "dir:${dir}=$owner" >> "$fp"
        else
            echo "dir:${dir}=missing" >> "$fp"
        fi
    done

    pass "guest fingerprint captured"
    echo ""
    echo "  Fingerprint ($fp):"
    sed 's/^/    /' "$fp"

    # Copy fingerprint to a well-known location for cross-platform comparison
    local platform
    platform=$(uname -s | tr '[:upper:]' '[:lower:]')
    local dest="$tmpdir/../fingerprint-${platform}.txt"
    cp "$fp" "$dest" 2>/dev/null || true
}

# Prove that every management surface selected for a vsock-mode Firecracker
# instance remains usable after the guest IP path is deliberately removed.
# The NIC remains configured for compatibility and recovery; this test only
# establishes control-plane independence.
test_vsock_control_without_guest_network() {
    echo ""
    echo "=== Phase: vsock control without guest network ==="

    if [[ "$(uname -s)" != Linux ]]; then
        skip "vsock control without guest network" "Firecracker-only"
        return
    fi

    local alias="coop-$INSTANCE"
    local ssh_cfg="$HOME/.ssh/config"
    local marker="# coop START $alias"
    if ! coop ssh-config "$INSTANCE"; then
        fail "generated SSH config installs for vsock instance" "stderr: $HARNESS_ERR"
        return
    fi
    if grep -A12 -F "$marker" "$ssh_cfg" 2>/dev/null \
        | grep -q 'ProxyCommand .*__vsock-proxy'; then
        pass "generated SSH config selects the vsock ProxyCommand"
    else
        fail "generated SSH config selects the vsock ProxyCommand" \
            "block missing ProxyCommand"
    fi

    if guest_exec sudo ip link set eth0 down \
        && guest_exec sh -c "! ip -4 addr show dev eth0 | grep -q 'inet '"; then
        pass "guest eth0 is down"
    else
        fail "guest eth0 is down" "stderr: $(guest_stderr)"
        coop ssh-config "$INSTANCE" --clean >/dev/null 2>&1 || true
        return
    fi

    local output=""
    if output=$(coop_exec printf exec-vsock-ok) && [[ "$output" == "exec-vsock-ok" ]]; then
        pass "exec works with eth0 down"
    else
        fail "exec works with eth0 down" "output: $output; stderr: $(guest_stderr)"
    fi
    if output=$(guest_exec printf shell-vsock-ok) && [[ "$output" == "shell-vsock-ok" ]]; then
        pass "shell works with eth0 down"
    else
        fail "shell works with eth0 down" "output: $output; stderr: $(guest_stderr)"
    fi
    if output=$(_timeout 30 ssh "$alias" printf config-vsock-ok 2>"$tmpdir/vsock-config-stderr") \
        && [[ "$output" == "config-vsock-ok" ]]; then
        pass "generated SSH config connects with eth0 down"
    else
        fail "generated SSH config connects with eth0 down" \
            "output: $output; stderr: $(cat "$tmpdir/vsock-config-stderr" 2>/dev/null)"
    fi

    printf 'scp-vsock-ok\n' > "$tmpdir/vsock-scp.txt"
    if _timeout 30 scp "$tmpdir/vsock-scp.txt" "$alias:/tmp/vsock-scp.txt" \
        2>"$tmpdir/vsock-scp-stderr" \
        && output=$(guest_exec cat /tmp/vsock-scp.txt) \
        && [[ "$output" == "scp-vsock-ok" ]]; then
        pass "scp works with eth0 down"
    else
        fail "scp works with eth0 down" \
            "output: $output; stderr: $(cat "$tmpdir/vsock-scp-stderr" 2>/dev/null)"
    fi

    printf 'rsync-vsock-ok\n' > "$tmpdir/vsock-rsync.txt"
    if _timeout 30 rsync -a "$tmpdir/vsock-rsync.txt" "$alias:/tmp/vsock-rsync.txt" \
        2>"$tmpdir/vsock-rsync-stderr" \
        && output=$(guest_exec cat /tmp/vsock-rsync.txt) \
        && [[ "$output" == "rsync-vsock-ok" ]]; then
        pass "rsync works with eth0 down"
    else
        fail "rsync works with eth0 down" \
            "output: $output; stderr: $(cat "$tmpdir/vsock-rsync-stderr" 2>/dev/null)"
    fi

    local guest_http_port=18765
    local host_forward_port
    host_forward_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')
    guest_exec sh -c "cat > /tmp/vsock-forward.py <<'PYEOF'
import socket
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', $guest_http_port))
s.listen(1)
c, _ = s.accept()
c.recv(65536)
body = b'local-forward-vsock-ok'
c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s' % (len(body), body))
c.close()
PYEOF
nohup python3 /tmp/vsock-forward.py >/tmp/vsock-forward.log 2>&1 &" || true
    sleep 1
    ssh -N -o ExitOnForwardFailure=yes \
        -L "127.0.0.1:${host_forward_port}:127.0.0.1:${guest_http_port}" \
        "$alias" >"$tmpdir/vsock-local-forward-out" 2>&1 &
    local local_forward_pid=$!
    sleep 1
    if output=$(curl -fsS --max-time 5 "http://127.0.0.1:${host_forward_port}/") \
        && [[ "$output" == "local-forward-vsock-ok" ]]; then
        pass "SSH local forwarding works with eth0 down"
    else
        fail "SSH local forwarding works with eth0 down" \
            "output: $output; ssh: $(cat "$tmpdir/vsock-local-forward-out" 2>/dev/null)"
    fi
    kill "$local_forward_pid" 2>/dev/null || true
    wait "$local_forward_pid" 2>/dev/null || true

    local host_http_port guest_reverse_port=18766
    host_http_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')
    cat > "$tmpdir/vsock-host-http.py" <<'PYEOF'
import socket, sys
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', int(sys.argv[1])))
s.listen(1)
c, _ = s.accept()
c.recv(65536)
body = b'reverse-forward-vsock-ok'
c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s' % (len(body), body))
c.close()
PYEOF
    python3 "$tmpdir/vsock-host-http.py" "$host_http_port" \
        >"$tmpdir/vsock-host-http-out" 2>&1 &
    local host_http_pid=$!
    ssh -N -o ExitOnForwardFailure=yes \
        -R "127.0.0.1:${guest_reverse_port}:127.0.0.1:${host_http_port}" \
        "$alias" >"$tmpdir/vsock-reverse-forward-out" 2>&1 &
    local reverse_forward_pid=$!
    sleep 1
    if output=$(guest_exec curl -fsS --max-time 5 "http://127.0.0.1:${guest_reverse_port}/") \
        && [[ "$output" == "reverse-forward-vsock-ok" ]]; then
        pass "SSH reverse forwarding works with eth0 down"
    else
        fail "SSH reverse forwarding works with eth0 down" \
            "output: $output; ssh: $(cat "$tmpdir/vsock-reverse-forward-out" 2>/dev/null)"
    fi
    kill "$reverse_forward_pid" "$host_http_pid" 2>/dev/null || true
    wait "$reverse_forward_pid" 2>/dev/null || true
    wait "$host_http_pid" 2>/dev/null || true

    # Leave two independent witnesses for the lifecycle operations below.
    # The shutdown hook is reached only through an orderly guest reboot; a
    # host SIGTERM fallback cannot create either marker. Masking networkd makes
    # the following boot unable to regain the legacy TCP control path before
    # `coop start` declares the guest ready.
    local shutdown_witness="coop-vsock-graceful-${INSTANCE}-$$"
    local shutdown_service="/etc/systemd/system/coop-vsock-test-witness.service"
    if guest_exec sudo sh -c "printf '%s\n' '[Unit]' 'Description=coop vsock integration shutdown witness' '[Service]' 'Type=oneshot' 'ExecStart=/bin/true' 'RemainAfterExit=yes' \"ExecStop=/bin/sh -c 'echo $shutdown_witness > /dev/ttyS0; touch /var/lib/$shutdown_witness'\" '[Install]' 'WantedBy=multi-user.target' > '$shutdown_service' && systemctl daemon-reload && systemctl enable --now coop-vsock-test-witness.service" \
        && guest_exec sudo systemctl mask systemd-networkd.service; then
        pass "install graceful-shutdown witness and disable boot networking"
    else
        fail "install graceful-shutdown witness and disable boot networking" \
            "stderr: $(guest_stderr)"
    fi

    local stop_started=$SECONDS stop_request_clean=""
    if coop stop "$INSTANCE"; then
        local stop_elapsed=$((SECONDS - stop_started))
        if (( stop_elapsed < 10 )) \
            && ! grep -q 'Cannot request graceful guest shutdown' <<<"$HARNESS_ERR"; then
            stop_request_clean=1
            pass "networkless stop completes without the SSH fallback diagnostic"
        else
            fail "networkless stop completes without the SSH fallback diagnostic" \
                "elapsed=${stop_elapsed}s; stderr: $HARNESS_ERR"
        fi
    else
        fail "networkless stop completes without the SSH fallback diagnostic" \
            "stderr: $HARNESS_ERR"
    fi
    if coop start "$INSTANCE" --no-agents; then
        if [[ "$stop_request_clean" == 1 ]] \
            && guest_exec test -e "/var/lib/$shutdown_witness"; then
            pass "graceful shutdown request reaches the guest over vsock"
        else
            fail "graceful shutdown request reaches the guest over vsock" \
                "guest shutdown witness is missing"
        fi
        if guest_exec sh -c "! ip -4 addr show dev eth0 | grep -q 'inet '"; then
            pass "vsock boot readiness succeeds while TCP networking is disabled"
        else
            fail "vsock boot readiness succeeds while TCP networking is disabled" \
                "eth0 regained an address; stderr: $(guest_stderr)"
        fi
    else
        fail "vsock boot readiness succeeds while TCP networking is disabled" \
            "stderr: $HARNESS_ERR"
    fi
    if guest_exec sudo systemctl unmask systemd-networkd.service \
        && guest_exec sudo systemctl restart systemd-networkd.service \
        && guest_exec sh -c "for i in \$(seq 1 20); do ip -4 addr show dev eth0 | grep -q 'inet ' && exit 0; sleep 1; done; exit 1" \
        && guest_exec sudo systemctl disable --now coop-vsock-test-witness.service \
        && guest_exec sudo rm -f "$shutdown_service" "/var/lib/$shutdown_witness" \
        && guest_exec sudo systemctl daemon-reload; then
        pass "restore guest networking after vsock boot proof"
    else
        fail "restore guest networking after vsock boot proof" "stderr: $(guest_stderr)"
    fi
    coop ssh-config "$INSTANCE" --clean >/dev/null 2>&1 || true
}

# Exercise the structural no-NIC mode and both restart-gated transition
# directions. The suite config uses vsock control and --no-agents keeps this
# phase independent of real provider credentials while proving the structural
# no-NIC state and representative control/file-transfer paths over vsock.
test_firecracker_isolated_network_mode() {
    echo ""
    echo "=== Phase: Firecracker isolated network mode ==="

    if [[ "$(uname -s)" != Linux ]]; then
        if coop network "$INSTANCE" \
            && [[ "$HARNESS_OUT" == *"unsupported (Lima)"* ]]; then
            pass "Lima reports Firecracker network mode as unsupported"
        else
            fail "Lima reports Firecracker network mode as unsupported" \
                "stdout=$HARNESS_OUT stderr=$HARNESS_ERR"
        fi
        if coop network "$INSTANCE" isolated; then
            fail "Lima refuses Firecracker network mode changes" \
                "command unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"unsupported by the Lima backend"* ]]; then
            pass "Lima refuses Firecracker network mode changes"
        else
            fail "Lima refuses Firecracker network mode changes" \
                "stderr=$HARNESS_ERR"
        fi
        return
    fi

    local instance_dir="$HOME/.coop/instances/$INSTANCE"
    local state="$instance_dir/instance.json"
    local vm_config="$instance_dir/vm_config.json"
    local tap_index tap marker output alias="coop-$INSTANCE"
    tap_index=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index"])' "$state")
    tap="tap${tap_index}"
    marker="isolated-mode-marker-$$"

    local new_name="${INSTANCE}-isolated-new"
    local new_cfg="$tmpdir/isolated-new-config.toml"
    local new_ws="$tmpdir/isolated-new-workspace"
    local isolated_grok_config="$tmpdir/isolated-grok-config"
    local workspace_marker="isolated-workspace-sync-$$"
    mkdir -p "$new_ws"
    printf '%s\n' "$workspace_marker" > "$new_ws/host-sentinel.txt"
    mkdir -p "$isolated_grok_config"
    printf '%s\n' '{"access_token":"must-not-copy-while-isolated"}' \
        > "$isolated_grok_config/auth.json"
    cat > "$new_cfg" <<'CFGEOF'
[grok]
config_dir = "__ISOLATED_GROK_CONFIG__"

[claude]
github = "off"
api_key = "sk-ant-isolated-direct-auth-must-not-forward"
marketplaces = ["owner/pending-remote-marketplace"]

[codex]
api_key = "sk-isolated-direct-auth-must-not-forward"

[vm]
firecracker_control = "vsock"
firecracker_network = "isolated"
CFGEOF
    sed -i.bak "s|__ISOLATED_GROK_CONFIG__|$isolated_grok_config|" "$new_cfg"
    local pending_name="${new_name}-pending"
    local pending_ws="$tmpdir/${pending_name}-workspace"
    mkdir -p "$pending_ws"
    if coop --config "$new_cfg" up "$pending_ws" --name "$pending_name"; then
        fail "isolated pending remote install fails before VMM/network setup" \
            "startup unexpectedly succeeded"
    elif [[ "$HARNESS_ERR" == *"pending remote marketplace/plugin installation"* ]] \
        && ! test -f "$HOME/.coop/instances/$pending_name/firecracker.pid"; then
        local pending_tap=""
        if test -f "$HOME/.coop/instances/$pending_name/instance.json"; then
            local pending_index
            pending_index=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index"])' \
                "$HOME/.coop/instances/$pending_name/instance.json")
            pending_tap="tap${pending_index}"
        fi
        if [[ -z "$pending_tap" ]] || ! ip link show "$pending_tap" >/dev/null 2>&1; then
            pass "isolated pending remote install fails before VMM/network setup"
        else
            fail "isolated pending remote install fails before VMM/network setup" \
                "unexpected host link $pending_tap"
        fi
    else
        fail "isolated pending remote install fails before VMM/network setup" \
            "stderr=$HARNESS_ERR"
    fi
    coop --config "$new_cfg" destroy "$pending_name" >/dev/null 2>&1 || true

    local git_name="${new_name}-git"
    if coop --config "$new_cfg" up --git-repo https://example.com/owner/repo.git \
        --name "$git_name" --no-agents --no-prompt; then
        fail "isolated --git-repo fails before VMM/network setup" \
            "startup unexpectedly succeeded"
    elif [[ "$HARNESS_ERR" == *"--git-repo requires guest network access"* ]] \
        && ! test -f "$HOME/.coop/instances/$git_name/firecracker.pid"; then
        pass "isolated --git-repo fails before VMM/network setup"
    else
        fail "isolated --git-repo fails before VMM/network setup" "stderr=$HARNESS_ERR"
    fi
    coop --config "$new_cfg" destroy "$git_name" >/dev/null 2>&1 || true

    if coop --config "$new_cfg" up "$new_ws" --name "$new_name" --no-agents; then
        STARTED_INSTANCES+=("$new_name")
        local new_state="$HOME/.coop/instances/$new_name/instance.json"
        local new_vm_config="$HOME/.coop/instances/$new_name/vm_config.json"
        local new_index new_tap
        new_index=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["index"])' "$new_state")
        new_tap="tap${new_index}"
        if grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))["network-interfaces"] == []' "$new_vm_config" \
            && ! ip link show "$new_tap" >/dev/null 2>&1 \
            && ip link show "$tap" >/dev/null 2>&1 \
            && coop --config "$new_cfg" exec "$new_name" -- true \
            && coop_exec true; then
            pass "new configured isolated VM runs beside an open VM without its own TAP"
        else
            fail "new configured isolated VM runs beside an open VM without its own TAP" \
                "isolated tap=$new_tap; open tap=$tap"
        fi
        if coop --config "$new_cfg" exec "$new_name" -- \
            grep -Fx "$workspace_marker" /workspace/host-sentinel.txt; then
            pass "initial workspace sync reaches an isolated VM over vsock"
        else
            fail "initial workspace sync reaches an isolated VM over vsock" \
                "stdout=$HARNESS_OUT stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" network "$new_name" \
            && [[ "$HARNESS_OUT" == *"Network:  isolated"* ]] \
            && [[ "$HARNESS_OUT" == *"State:    running"* ]]; then
            pass "network query reports isolated selection and running state"
        else
            fail "network query reports isolated selection and running state" \
                "stdout=$HARNESS_OUT stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" exec "$new_name" -- env \
            && ! echo "$HARNESS_OUT" | grep -Eq \
                '^(ANTHROPIC_API_KEY|OPENAI_API_KEY|XAI_API_KEY|GITHUB_TOKEN|GH_TOKEN)=' \
            && coop --config "$new_cfg" exec "$new_name" -- \
                test ! -e /home/ubuntu/.grok/auth.json; then
            pass "isolated direct-auth credentials and Grok auth are absent from the guest"
        else
            fail "isolated direct-auth credentials and Grok auth are absent from the guest" \
                "guest env leaked a provider credential"
        fi
        if coop --config "$new_cfg" claude "$new_name" -- --version; then
            fail "isolated Claude direct-auth launch requires a proxy" \
                "launch unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"requires a configured anthropic credential proxy"* ]]; then
            pass "isolated Claude direct-auth launch requires a proxy"
        else
            fail "isolated Claude direct-auth launch requires a proxy" "stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" codex "$new_name" -- --version; then
            fail "isolated Codex direct-auth launch requires a proxy" \
                "launch unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"requires a configured openai credential proxy"* ]]; then
            pass "isolated Codex direct-auth launch requires a proxy"
        else
            fail "isolated Codex direct-auth launch requires a proxy" "stderr=$HARNESS_ERR"
        fi

        local isolated_snapshot="${new_name}-snapshot"
        if coop --config "$new_cfg" stop "$new_name" \
            && coop --config "$new_cfg" commit "$new_name" --image "$isolated_snapshot" \
            && grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && coop --config "$new_cfg" restore "$new_name" --image "$isolated_snapshot" \
            && grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && coop --config "$new_cfg" restore "$new_name" --image "$isolated_snapshot" \
                --reprovision --no-agents --no-prompt -y \
            && grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && ! ip link show "$new_tap" >/dev/null 2>&1 \
            && coop --config "$new_cfg" exec "$new_name" -- \
                sh -c '! ip link show eth0 >/dev/null 2>&1'; then
            pass "commit, restore, and reprovision preserve isolated instance state"
        else
            fail "commit, restore, and reprovision preserve isolated instance state" \
                "state=$(cat "$new_state" 2>/dev/null); stderr=$HARNESS_ERR"
        fi

        local isolated_pid isolated_exited=0
        isolated_pid=$(cat "$HOME/.coop/instances/$new_name/firecracker.pid" 2>/dev/null || true)
        if [[ -n "$isolated_pid" ]] && sudo -n kill -9 "$isolated_pid"; then
            for _ in {1..50}; do
                if ! sudo -n kill -0 "$isolated_pid" 2>/dev/null; then
                    isolated_exited=1
                    break
                fi
                sleep 0.1
            done
        fi
        if [[ "$isolated_exited" -eq 1 ]] \
            && coop --config "$new_cfg" stop "$new_name" \
            && coop --config "$new_cfg" start "$new_name" --no-agents \
            && grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && ! ip link show "$new_tap" >/dev/null 2>&1 \
            && coop --config "$new_cfg" exec "$new_name" -- true; then
            pass "isolated state recovers after abrupt VMM loss and stale runtime cleanup"
        else
            fail "isolated state recovers after abrupt VMM loss and stale runtime cleanup" \
                "pid=${isolated_pid:-missing} exited=$isolated_exited stderr=$HARNESS_ERR"
        fi

        local from_snapshot="${new_name}-from-snapshot"
        local open_cfg="$tmpdir/isolated-snapshot-open-config.toml"
        local from_snapshot_ws="$tmpdir/${from_snapshot}-workspace"
        mkdir -p "$from_snapshot_ws"
        sed 's/firecracker_network = "isolated"/firecracker_network = "open"/' \
            "$new_cfg" > "$open_cfg"
        if coop --config "$open_cfg" up "$from_snapshot_ws" --name "$from_snapshot" \
            --image "$isolated_snapshot" --no-agents \
            && grep -q '"firecracker_control": "vsock"' \
                "$HOME/.coop/instances/$from_snapshot/instance.json"; then
            STARTED_INSTANCES+=("$from_snapshot")
            pass "committed image does not make a new instance intrinsically isolated"
        else
            fail "committed image does not make a new instance intrinsically isolated" \
                "stderr=$HARNESS_ERR"
        fi
        coop --config "$open_cfg" destroy "$from_snapshot" >/dev/null 2>&1 || true
        untrack_instance "$from_snapshot"

        local cleanup_fail_cfg="$tmpdir/isolated-cleanup-fail-config.toml"
        cp "$new_cfg" "$cleanup_fail_cfg"
        cat >> "$cleanup_fail_cfg" <<'CFGEOF'

[network.host_tools]
sudo = "/bin/false"
CFGEOF
        if coop --config "$new_cfg" stop "$new_name" \
            && sudo ip tuntap add dev "$new_tap" mode tap user "$(id -un)" \
            && sudo ip link set "$new_tap" up \
            && ! coop --config "$cleanup_fail_cfg" network "$new_name" open \
            && grep -q '"firecracker_control": "vsock_isolated"' "$new_state" \
            && ip link show "$new_tap" >/dev/null 2>&1; then
            pass "cleanup failure preserves prior isolated mode and stale resource"
        else
            fail "cleanup failure preserves prior isolated mode and stale resource" \
                "state=$(cat "$new_state" 2>/dev/null); stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" stop "$new_name" \
            && ! ip link show "$new_tap" >/dev/null 2>&1 \
            && coop --config "$new_cfg" start "$new_name" --no-agents; then
            pass "retry recovers after transition cleanup failure"
        else
            fail "retry recovers after transition cleanup failure" "stderr=$HARNESS_ERR"
        fi

        local setup_fail_cfg="$tmpdir/isolated-setup-fail-config.toml"
        cp "$new_cfg" "$setup_fail_cfg"
        cat >> "$setup_fail_cfg" <<'CFGEOF'

[network.host_tools]
bridge = "/bin/false"
CFGEOF
        if coop --config "$setup_fail_cfg" network "$new_name" open --restart --no-agents; then
            fail "target network setup failure leaves requested mode stopped" \
                "transition unexpectedly succeeded"
        elif grep -q '"firecracker_control": "vsock"' "$new_state" \
            && ! test -f "$HOME/.coop/instances/$new_name/firecracker.pid"; then
            pass "target network setup failure leaves requested mode stopped"
        else
            fail "target network setup failure leaves requested mode stopped" \
                "state=$(cat "$new_state" 2>/dev/null); stderr=$HARNESS_ERR"
        fi
        coop --config "$new_cfg" stop "$new_name" >/dev/null 2>&1 || true
        if coop --config "$new_cfg" network "$new_name" isolated \
            && coop --config "$new_cfg" start "$new_name" --no-agents; then
            pass "recover isolated VM after target setup failure"
        else
            fail "recover isolated VM after target setup failure" "stderr=$HARNESS_ERR"
        fi

        local boot_fail_cfg="$tmpdir/isolated-boot-fail-config.toml"
        cp "$new_cfg" "$boot_fail_cfg"
        local bad_kernel="$tmpdir/isolated-not-a-kernel"
        printf 'not a kernel\n' > "$bad_kernel"
        printf 'kernel_path = "%s"\n' "$bad_kernel" >> "$boot_fail_cfg"
        if coop --config "$boot_fail_cfg" network "$new_name" open --restart --no-agents; then
            fail "target VMM boot failure leaves requested mode stopped and cleaned" \
                "transition unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"Firecracker"* && "$HARNESS_ERR" == *"exited"* ]] \
            && grep -q '"firecracker_control": "vsock"' "$new_state" \
            && ! test -f "$HOME/.coop/instances/$new_name/firecracker.pid" \
            && ! ip link show "$new_tap" >/dev/null 2>&1; then
            pass "target VMM boot failure leaves requested mode stopped and cleaned"
        else
            fail "target VMM boot failure leaves requested mode stopped and cleaned" \
                "state=$(cat "$new_state" 2>/dev/null); stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" network "$new_name" isolated \
            && coop --config "$new_cfg" start "$new_name" --no-agents \
            && coop --config "$new_cfg" exec "$new_name" -- \
                sudo systemctl disable --now coop-vsock-ssh.socket; then
            pass "prepare isolated vsock-readiness failure"
        else
            fail "prepare isolated vsock-readiness failure" "stderr=$HARNESS_ERR"
        fi
        if coop --config "$new_cfg" network "$new_name" open --restart --no-agents; then
            fail "target vsock readiness failure leaves requested mode stopped and cleaned" \
                "transition unexpectedly succeeded"
        elif grep -q '"firecracker_control": "vsock"' "$new_state" \
            && ! test -f "$HOME/.coop/instances/$new_name/firecracker.pid" \
            && ! ip link show "$new_tap" >/dev/null 2>&1; then
            pass "target vsock readiness failure leaves requested mode stopped and cleaned"
        else
            fail "target vsock readiness failure leaves requested mode stopped and cleaned" \
                "state=$(cat "$new_state" 2>/dev/null); stderr=$HARNESS_ERR"
        fi
        coop --config "$new_cfg" network "$new_name" isolated >/dev/null 2>&1 || true
        coop --config "$new_cfg" destroy "$new_name" >/dev/null 2>&1 || true
        if ! test -e "$HOME/.coop/instances/$new_name" \
            && ! ip link show "$new_tap" >/dev/null 2>&1; then
            pass "destroy cleans an instance whose persisted selection is isolated"
        else
            fail "destroy cleans an instance whose persisted selection is isolated" \
                "instance directory or TAP remains"
        fi
        coop --config "$new_cfg" images --delete "$isolated_snapshot" >/dev/null 2>&1 || true
    else
        fail "new configured isolated VM runs beside an open VM without its own TAP" \
            "stderr=$HARNESS_ERR"
    fi

    if coop network \
        && [[ "$HARNESS_OUT" == *"Instance: $INSTANCE"* ]] \
        && [[ "$HARNESS_OUT" == *"Network:  open"* ]] \
        && [[ "$HARNESS_OUT" == *"State:    running"* ]]; then
        pass "network query auto-resolves the sole open instance"
    elif [[ "$HARNESS_ERR" == *"Multiple instances exist"* ]]; then
        skip "network query auto-resolves the sole open instance" \
            "other instances exist on the shared test host"
    else
        fail "network query auto-resolves the sole open instance" \
            "stdout=$HARNESS_OUT stderr=$HARNESS_ERR"
    fi

    local restart_preflight_cfg="$tmpdir/isolated-restart-preflight-config.toml"
    cat > "$restart_preflight_cfg" <<CFGEOF
[grok]
config_dir = "$tmpdir/does-not-exist-for-network-preflight"
CFGEOF
    if coop --config "$restart_preflight_cfg" network "$INSTANCE" isolated \
        --restart --no-agents; then
        fail "network restart boot preflight refuses before stopping the running VM" \
            "transition unexpectedly succeeded"
    elif grep -q '"firecracker_control": "vsock"' "$state" \
        && guest_exec true; then
        pass "network restart boot preflight refuses before stopping the running VM"
    else
        fail "network restart boot preflight refuses before stopping the running VM" \
            "state=$(cat "$state" 2>/dev/null); stderr=$HARNESS_ERR"
    fi

    if guest_exec sh -c "printf '%s' '$marker' > ./isolated-mode-marker" \
        && coop stop "$INSTANCE" \
        && sudo ip tuntap add dev "$tap" mode tap user "$(id -un)" \
        && sudo ip link set "$tap" up \
        && coop network "$INSTANCE" isolated \
        && ! ip link show "$tap" >/dev/null 2>&1 \
        && coop start "$INSTANCE" --no-agents; then
        pass "stopped transition needs no proxy and removes a stale prior-mode TAP"
    else
        fail "stopped transition needs no proxy and removes a stale prior-mode TAP" \
            "coop stderr: $HARNESS_ERR; guest stderr: $(guest_stderr)"
        sudo ip link del "$tap" >/dev/null 2>&1 || true
        return
    fi

    if grep -q '"firecracker_control": "vsock_isolated"' "$state" \
        && python3 -c 'import json,sys; assert json.load(open(sys.argv[1]))["network-interfaces"] == []' "$vm_config"; then
        pass "isolated state is downgrade-rejecting and Firecracker config has no NIC"
    else
        fail "isolated state is downgrade-rejecting and Firecracker config has no NIC" \
            "state=$(cat "$state" 2>/dev/null); config=$(cat "$vm_config" 2>/dev/null)"
    fi

    if ! ip link show "$tap" >/dev/null 2>&1; then
        pass "isolated start creates no per-instance TAP"
    else
        fail "isolated start creates no per-instance TAP" "host link $tap exists"
    fi

    if guest_exec sh -c \
        "ip link show lo >/dev/null && ! ip link show eth0 >/dev/null 2>&1 && ! ip route show default | grep -q ."; then
        pass "isolated guest has loopback but no eth0 or default route"
    else
        fail "isolated guest has loopback but no eth0 or default route" \
            "stderr: $(guest_stderr)"
    fi

    if guest_exec sh -c \
        "! timeout 5 curl -kfsS https://1.1.1.1 >/dev/null 2>&1 \
         && ! getent hosts example.com >/dev/null 2>&1 \
         && ! ip route get 172.16.0.1 >/dev/null 2>&1 \
         && ! python3 -c 'import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b\"x\", (\"1.1.1.1\", 53))' >/dev/null 2>&1"; then
        pass "isolated guest public-IP, UDP, DNS, and host-address probes fail"
    else
        fail "isolated guest public-IP, UDP, DNS, and host-address probes fail" \
            "stderr: $(guest_stderr)"
    fi

    if output=$(coop_exec printf isolated-exec-ok) && [[ "$output" == "isolated-exec-ok" ]] \
        && output=$(guest_exec cat ./isolated-mode-marker) && [[ "$output" == "$marker" ]]; then
        pass "exec and persistent disk state survive the isolated restart over vsock"
    else
        fail "exec and persistent disk state survive the isolated restart over vsock" \
            "output=$output; stderr: $(guest_stderr)"
    fi
    printf 'isolated-rsync-ok\n' > "$tmpdir/isolated-rsync.txt"
    if coop ssh-config "$INSTANCE" \
        && _timeout 30 rsync -a "$tmpdir/isolated-rsync.txt" "$alias:./isolated-rsync.txt" \
        2>"$tmpdir/isolated-rsync-stderr" \
        && output=$(guest_exec cat ./isolated-rsync.txt) \
        && [[ "$output" == "isolated-rsync-ok" ]]; then
        pass "rsync works through the isolated vsock target"
    else
        fail "rsync works through the isolated vsock target" \
            "output=$output; stderr=$(cat "$tmpdir/isolated-rsync-stderr" 2>/dev/null)"
    fi

    local guest_http_port=18767 host_forward_port local_forward_pid
    host_forward_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')
    guest_exec sh -c "cat > /tmp/isolated-forward.py <<'PYEOF'
import socket
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', $guest_http_port))
s.listen(1)
c, _ = s.accept()
c.recv(65536)
body = b'isolated-forward-ok'
c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s' % (len(body), body))
c.close()
PYEOF
nohup python3 /tmp/isolated-forward.py >/tmp/isolated-forward.log 2>&1 &" || true
    ssh -N -o ExitOnForwardFailure=yes \
        -L "127.0.0.1:${host_forward_port}:127.0.0.1:${guest_http_port}" \
        "$alias" >"$tmpdir/isolated-forward-out" 2>&1 &
    local_forward_pid=$!
    sleep 1
    if output=$(curl -fsS --max-time 5 "http://127.0.0.1:${host_forward_port}/") \
        && [[ "$output" == "isolated-forward-ok" ]]; then
        pass "local forwarding works through the isolated vsock target"
    else
        fail "local forwarding works through the isolated vsock target" \
            "output=$output; ssh=$(cat "$tmpdir/isolated-forward-out" 2>/dev/null)"
    fi
    kill "$local_forward_pid" 2>/dev/null || true
    wait "$local_forward_pid" 2>/dev/null || true

    if coop ssh-config "$INSTANCE" \
        && grep -A12 -F "# coop START $alias" "$HOME/.ssh/config" \
            | grep -q 'ProxyCommand .*__vsock-proxy'; then
        pass "isolated generated SSH config retains the vsock ProxyCommand"
    else
        fail "isolated generated SSH config retains the vsock ProxyCommand" \
            "stderr: $HARNESS_ERR"
    fi
    printf 'isolated-scp-ok\n' > "$tmpdir/isolated-scp.txt"
    if _timeout 30 scp "$tmpdir/isolated-scp.txt" "$alias:/tmp/isolated-scp.txt" \
        2>"$tmpdir/isolated-scp-stderr" \
        && output=$(guest_exec cat /tmp/isolated-scp.txt) \
        && [[ "$output" == "isolated-scp-ok" ]]; then
        pass "SCP works through the isolated vsock target"
    else
        fail "SCP works through the isolated vsock target" \
            "output=$output; stderr=$(cat "$tmpdir/isolated-scp-stderr" 2>/dev/null)"
    fi

    if coop status "$INSTANCE" --json \
        && grep -q '"network": "isolated"' <<<"$HARNESS_OUT" \
        && coop list --json \
        && grep -q '"network": "isolated"' <<<"$HARNESS_OUT"; then
        pass "status and list JSON report the stable isolated enum"
    else
        fail "status and list JSON report the stable isolated enum" \
            "stdout: $HARNESS_OUT; stderr: $HARNESS_ERR"
    fi

    if coop network "$INSTANCE" open; then
        fail "running transition without --restart refuses before mutation" \
            "command unexpectedly succeeded"
    elif grep -q '"firecracker_control": "vsock_isolated"' "$state" \
        && guest_exec true; then
        pass "running transition without --restart refuses before mutation"
    else
        fail "running transition without --restart refuses before mutation" \
            "state=$(cat "$state" 2>/dev/null); stderr=$HARNESS_ERR"
    fi

    if coop network "$INSTANCE" open --restart --no-agents \
        && guest_exec sh -c "test \"\$(cat ./isolated-mode-marker)\" = '$marker'" \
        && guest_exec curl -fsS --max-time 15 https://example.com >/dev/null; then
        pass "transition to open preserves disk state and restores ordinary egress"
    else
        fail "transition to open preserves disk state and restores ordinary egress" \
            "coop stderr: $HARNESS_ERR; guest stderr: $(guest_stderr)"
    fi

    if coop network "$INSTANCE" isolated --restart --no-agents \
        && coop stop "$INSTANCE" \
        && coop start "$INSTANCE" --no-agents \
        && guest_exec sh -c "! ip link show eth0 >/dev/null 2>&1 && ! ip route show default | grep -q ."; then
        pass "isolated selection persists across an independent stop/start"
    else
        fail "isolated selection persists across an independent stop/start" \
            "coop stderr: $HARNESS_ERR; guest stderr: $(guest_stderr)"
    fi

    if coop network "$INSTANCE" open --restart --no-agents; then
        pass "restore open networking for subsequent integration phases"
    else
        fail "restore open networking for subsequent integration phases" \
            "stderr: $HARNESS_ERR"
    fi
    coop ssh-config "$INSTANCE" --clean >/dev/null 2>&1 || true
}

# Old instance.json files have no firecracker_control field and must continue
# to select TCP without being rewritten merely because the instance was read.
# Reuse the primary image/disk to keep this compatibility proof bounded.
test_legacy_firecracker_control_compatibility() {
    echo ""
    echo "=== Phase: legacy Firecracker control compatibility ==="

    if [[ "$(uname -s)" != Linux ]]; then
        skip "legacy Firecracker control compatibility" "Firecracker-only"
        return
    fi

    local state="$HOME/.coop/instances/$INSTANCE/instance.json"
    if ! guest_exec sudo systemctl disable coop-vsock-ssh.socket; then
        fail "disable vsock listener before legacy compatibility proof" \
            "stderr: $(guest_stderr)"
        return
    fi
    if ! coop stop "$INSTANCE"; then
        fail "stop before legacy Firecracker compatibility proof" "stderr: $HARNESS_ERR"
        return
    fi
    if ! python3 - "$state" <<'PYEOF'
import json, os, sys
path = sys.argv[1]
with open(path) as f:
    state = json.load(f)
state.pop("firecracker_control", None)
staging = path + ".legacy-test"
with open(staging, "w") as f:
    json.dump(state, f, indent=2)
    f.write("\n")
os.replace(staging, path)
PYEOF
    then
        fail "create untagged legacy instance state fixture"
        coop start "$INSTANCE" --no-agents >/dev/null 2>&1 || true
        return
    fi
    local state_before
    state_before=$(cksum "$state")

    # Old stopped Firecracker VMs retain root-owned API and base vsock socket
    # entries after the PID file disappears. Recreate that directory state,
    # rather than testing only an untagged freshly stopped VM.
    local instance_dir="$HOME/.coop/instances/$INSTANCE"
    local api_socket="$instance_dir/firecracker.socket"
    local vsock_socket="$instance_dir/vsock.sock"
    if ! sudo -n python3 - "$api_socket" "$vsock_socket" <<'PYEOF'
import os, socket, sys
os.umask(0o022)
for path in sys.argv[1:]:
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(path)
    listener.close()
PYEOF
    then
        fail "create root-owned stopped legacy socket fixture"
        coop start "$INSTANCE" --no-agents >/dev/null 2>&1 || true
        return
    fi
    if [[ ! -e "$instance_dir/firecracker.pid" \
        && "$(stat -c '%U:%a' "$api_socket")" == root:755 \
        && "$(stat -c '%U:%a' "$vsock_socket")" == root:755 ]]; then
        pass "stopped legacy fixture has root-owned mode-0755 sockets and no PID"
    else
        fail "stopped legacy fixture has root-owned mode-0755 sockets and no PID"
    fi
    if coop status && sed -n '/^Stopped$/,$p' <<<"$HARNESS_OUT" | grep -E "^${INSTANCE}[[:space:]]" >/dev/null; then
        pass "bare status reports old stopped VM with stale sockets"
    else
        fail "bare status reports old stopped VM with stale sockets" \
            "stderr: $HARNESS_ERR"
    fi

    if coop start "$INSTANCE" --no-agents; then
        pass "untagged Firecracker instance starts over legacy TCP"
        if [[ ! -e "$api_socket" && -S "$vsock_socket" ]]; then
            pass "start removes stale API socket and replaces stale base vsock socket"
        else
            fail "start removes stale API socket and replaces stale base vsock socket"
        fi
    else
        fail "untagged Firecracker instance starts over legacy TCP" "stderr: $HARNESS_ERR"
    fi
    if guest_exec systemctl is-active --quiet coop-vsock-ssh.socket; then
        fail "untagged lifecycle keeps vsock unavailable" \
            "vsock listener unexpectedly active"
    else
        pass "untagged lifecycle keeps vsock unavailable"
    fi
    local output=""
    if output=$(guest_exec printf legacy-shell-ok) && [[ "$output" == "legacy-shell-ok" ]]; then
        pass "shell works for untagged legacy Firecracker instance"
    else
        fail "shell works for untagged legacy Firecracker instance" \
            "output: $output; stderr: $(guest_stderr)"
    fi
    if output=$(coop_exec printf legacy-exec-ok) && [[ "$output" == "legacy-exec-ok" ]]; then
        pass "exec works for untagged legacy Firecracker instance"
    else
        fail "exec works for untagged legacy Firecracker instance" \
            "output: $output; stderr: $(guest_stderr)"
    fi
    if ! guest_exec sudo systemctl enable coop-vsock-ssh.socket; then
        fail "re-enable vsock listener after legacy compatibility proof" \
            "stderr: $(guest_stderr)"
    fi
    if coop stop "$INSTANCE" && [[ "$(cksum "$state")" == "$state_before" ]]; then
        pass "legacy lifecycle does not eagerly rewrite untagged instance state"
    else
        fail "legacy lifecycle does not eagerly rewrite untagged instance state" \
            "stderr: $HARNESS_ERR"
    fi

    # Restore the suite's opt-in mode for all subsequent lifecycle phases.
    python3 - "$state" <<'PYEOF'
import json, os, sys
path = sys.argv[1]
with open(path) as f:
    state = json.load(f)
state["firecracker_control"] = "vsock"
staging = path + ".vsock-test"
with open(staging, "w") as f:
    json.dump(state, f, indent=2)
    f.write("\n")
os.replace(staging, path)
PYEOF
    if coop start "$INSTANCE" --no-agents; then
        pass "restore primary instance to vsock control mode"
    else
        fail "restore primary instance to vsock control mode" "stderr: $HARNESS_ERR"
    fi
}

# ── Stop / status-stopped / restart ───────────────────────────

test_stop_preserves_recent_writes() {
    echo ""
    echo "=== Phase: stop preserves recent guest writes ==="

    if coop_exec python3 -c '
from pathlib import Path
import os
root = Path.home() / ".coop-stop-durability-test"
root.mkdir(exist_ok=True)
(root / "changed").write_text("before")
(root / "deleted").write_text("before")
os.sync()
(root / "changed").write_text("after")
(root / "created").write_text("new")
(root / "deleted").unlink()
'; then
        pass "write guest disk changes before stop"
    else
        fail "write guest disk changes before stop" "stderr: $(guest_stderr)"
        return
    fi
    local service_unit=""
    if [[ "$(uname -s)" == Linux ]]; then
        local before_pid
        before_pid=$(cat "$HOME/.coop/instances/$INSTANCE/firecracker.pid" 2>/dev/null || true)
        service_unit=$(systemctl whoami "$before_pid" 2>/dev/null || true)
        if [[ "$service_unit" != coop-vmm-*.service ]]; then
            fail "stop fixture has a supervised Firecracker VMM" "unit=$service_unit"
            return
        fi
    fi
    if ! coop stop "$INSTANCE"; then
        fail "stop after recent writes" "stderr: $HARNESS_ERR"
        return
    fi
    if [[ -n "$service_unit" ]]; then
        local stopped_pid stopped_tasks
        stopped_pid=$(systemctl show --property=MainPID --value "$service_unit" 2>/dev/null || true)
        stopped_tasks=$(systemctl show --property=TasksCurrent --value "$service_unit" 2>/dev/null || true)
        if [[ "$stopped_pid" == 0 && ( "$stopped_tasks" == 0 || "$stopped_tasks" == "[not set]" ) ]]; then
            pass "stop reaps the Firecracker systemd service and cgroup"
        else
            fail "stop reaps the Firecracker systemd service and cgroup" \
                "unit=$service_unit main_pid=$stopped_pid tasks=$stopped_tasks"
        fi
    fi
    if ! coop start "$INSTANCE" --no-agents; then
        fail "restart after recent writes" "stderr: $HARNESS_ERR"
        return
    fi
    if coop_exec python3 -c '
from pathlib import Path
import shutil
root = Path.home() / ".coop-stop-durability-test"
assert (root / "changed").read_text() == "after", "overwrite lost"
assert (root / "created").read_text() == "new", "new file lost"
assert not (root / "deleted").exists(), "deleted file restored"
shutil.rmtree(root)
'; then
        pass "recent writes and deletion survive stop/start"
    else
        fail "recent writes and deletion survive stop/start" "stderr: $(guest_stderr)"
    fi
}

test_stop() {
    echo ""
    echo "=== Phase: stop ==="

    local ip tap="" fc_pid="" socket_path="" socket_metadata="" exited=0 vmm_uid=""
    if [[ "$(uname -s)" == Linux ]]; then
        local serial_marker="COOP_JAILED_LOG_SNAPSHOT_MARKER"
        if guest_exec sudo sh -c "printf '%s\\n' '$serial_marker' > /dev/ttyS0"; then
            local marker_seen=false
            for _ in {1..20}; do
                if coop logs "$INSTANCE" && [[ "$HARNESS_OUT" == *"$serial_marker"* ]]; then
                    marker_seen=true
                    break
                fi
                sleep 0.25
            done
            if [[ "$marker_seen" == true ]]; then
                pass "active jailed Firecracker logs include guest serial output"
            else
                fail "active jailed Firecracker logs include guest serial output" "$HARNESS_ERR"
            fi
        else
            fail "write guest serial marker before stop" "$(guest_stderr)"
        fi
        ip=$(guest_ip_of "$INSTANCE") || ip=""
        if [[ "$ip" =~ ^172\.16\.0\.([0-9]{1,3})$ ]] \
            && (( 10#${BASH_REMATCH[1]} >= 2 && 10#${BASH_REMATCH[1]} <= 254 )); then
            tap="tap$(( 10#${BASH_REMATCH[1]} - 2 ))"
            if [[ -e "/sys/class/net/$tap" ]]; then
                pass "instance TAP exists before stop"
            else
                fail "instance TAP exists before stop" "$tap is absent"
            fi
        else
            fail "guest address identifies stop TAP" "unexpected guest IPv4 address: $ip"
        fi

        # Firecracker runs without an API socket. Coop bind-mounts its jailed
        # base vsock socket inode into the private instance directory. Kill
        # the VMM without graceful cleanup to test abandoned mount recovery.
        fc_pid=$(cat "$HOME/.coop/instances/$INSTANCE/firecracker.pid" 2>/dev/null || true)
        vmm_uid=$(sudo awk '/^Uid:/ {print $2}' "/proc/$fc_pid/status" 2>/dev/null || true)
        instance_dir="$HOME/.coop/instances/$INSTANCE"
        socket_path="$HOME/.coop/instances/$INSTANCE/firecracker.socket"
        vsock_path="$HOME/.coop/instances/$INSTANCE/vsock.sock"
        directory_metadata=$(stat -c '%U:%a' "$instance_dir" 2>/dev/null || true)
        vsock_metadata=$(stat -c '%u:%a' "$vsock_path" 2>/dev/null || true)
        jailed_socket_inode=$(sudo -n stat -Lc '%d:%i' "/proc/$fc_pid/root/vsock.sock" 2>/dev/null || true)
        published_socket_inode=$(stat -Lc '%d:%i' "$vsock_path" 2>/dev/null || true)
        if [[ -n "$fc_pid" && ! -e "$socket_path" && -S "$vsock_path" \
            && "$directory_metadata" == "$(id -un):700" \
            && "$vsock_metadata" == "$vmm_uid:666" \
            && -n "$jailed_socket_inode" \
            && "$jailed_socket_inode" == "$published_socket_inode" ]] \
            && mountpoint -q "$vsock_path"; then
            pass "Firecracker has no API socket and pins the jailed vsock socket at the instance path"
            if sudo -n kill -9 "$fc_pid"; then
                for _ in {1..50}; do
                    if ! sudo -n kill -0 "$fc_pid" 2>/dev/null; then
                        exited=1
                        break
                    fi
                    sleep 0.1
                done
                if [[ "$exited" -eq 1 && -S "$vsock_path" ]]; then
                    pass "unexpected Firecracker exit leaves the pinned vsock socket"
                else
                    fail "unexpected Firecracker exit leaves the pinned vsock socket" \
                        "pid_alive=$(( 1 - exited )) socket_exists=$( [[ -S "$vsock_path" ]] && echo yes || echo no )"
                fi
            else
                fail "simulate unexpected Firecracker exit" "could not kill PID $fc_pid"
            fi
        else
            fail "Firecracker stop fixture has no API and a pinned mode-0666 vsock socket" \
                "pid=${fc_pid:-<missing>} dir=${directory_metadata:-missing} api=$( [[ -e "$socket_path" ]] && echo present || echo absent ) vsock=${vsock_metadata:-missing}"
        fi
    fi

    if coop stop "$INSTANCE"; then
        pass "stop exits 0"
    else
        fail "stop exits 0" "exit code: $?"
    fi
    if [[ "$(uname -s)" == Linux ]]; then
        local saved_log="$HOME/.coop/instances/$INSTANCE/firecracker.log" saved_bytes
        saved_bytes=$(stat -c %s "$saved_log" 2>/dev/null || echo 0)
        if [[ -f "$saved_log" && "$saved_bytes" -gt 0 \
            && "$saved_bytes" -le 16777216 ]] \
            && grep -Fq -- "$serial_marker" "$saved_log" \
            && coop logs "$INSTANCE" \
            && [[ "$HARNESS_OUT" == *"$serial_marker"* ]]; then
            pass "stopped VMM retains guest serial output in its bounded journal snapshot"
        else
            fail "stopped VMM retains guest serial output in its bounded journal snapshot" \
                "saved log bytes=$saved_bytes"
        fi
    fi
    if [[ -n "$tap" ]]; then
        if [[ -e "/sys/class/net/$tap" ]]; then
            fail "stop removes instance TAP" "$tap still exists"
        else
            pass "stop removes instance TAP"
        fi
        if [[ -e "$HOME/.coop/instances/$INSTANCE/firecracker.pid" ]]; then
            fail "stop removes stale Firecracker PID file" "PID file still exists"
        else
            pass "stop removes stale Firecracker PID file"
        fi
        if [[ -e "$socket_path" || -e "$vsock_path" ]]; then
            fail "stop removes stale Firecracker runtime sockets" \
                "api=$( [[ -e "$socket_path" ]] && echo present || echo absent ) vsock=$( [[ -e "$vsock_path" ]] && echo present || echo absent )"
        else
            pass "stop removes stale Firecracker runtime sockets"
        fi
    fi
}

test_stop_idempotency() {
    echo ""
    echo "=== Phase: stop idempotency ==="

    # The primary instance was just stopped by test_stop. Reuse that state
    # instead of booting a throwaway VM solely to stop it twice.
    local rc=0
    "$BINARY" stop "$INSTANCE" >/dev/null 2>&1 || rc=$?
    if [[ $rc -eq 0 ]]; then
        pass "second stop succeeds (idempotent)"
    else
        fail "second stop is idempotent" "exit code: $rc"
    fi
}

test_auto_resolve_stopped() {
    echo ""
    echo "=== Phase: auto-resolve (single stopped) ==="

    # With one stopped instance and no running instances, commands
    # that need a running instance should fail with a helpful message.
    # Skip if other instances are running (pre-existing state).

    local running_count
    running_count=$(RUST_LOG=off "$BINARY" list --json 2>/dev/null | grep -c '"state": "running"' || true)

    if [[ "$running_count" -gt 0 ]]; then
        skip "shell rejects when only stopped instances exist" "$running_count still running"
        return
    fi

    if coop_fails shell -- echo "should-not-work"; then
        pass "shell rejects when only stopped instances exist"
        if echo "$HARNESS_ERR" | grep -qi "stopped"; then
            pass "shell error mentions instance is stopped"
        else
            fail "shell error mentions instance is stopped" "stderr: $HARNESS_ERR"
        fi
    else
        fail "shell rejects when only stopped instances exist" "should have failed"
    fi
}

test_list_stopped() {
    echo ""
    echo "=== Phase: list (stopped) ==="

    if coop list; then
        pass "list exits 0 after stop"
    else
        fail "list exits 0 after stop" "exit code: $?"
    fi

    local expected_network="open"
    if [[ "$(uname -s)" == "Darwin" ]]; then
        expected_network="n/a"
    fi
    if echo "$HARNESS_OUT" | sed -n '/^Stopped$/,$p' | grep -qE "^${INSTANCE} +${expected_network}\$"; then
        pass "list shows instance as stopped"
    else
        fail "list shows instance as stopped" "got: $HARNESS_OUT"
    fi
}

test_list_empty() {
    echo ""
    echo "=== Phase: list (no instances) ==="

    if ! coop list; then
        fail "list exits 0 with no instances" "exit code: $?"
        return
    fi

    # Dev/CI hosts may carry long-lived instances unrelated to this run.
    # Assert what this phase actually owns: the just-destroyed `$INSTANCE`
    # is gone. The empty-state message is only asserted on a clean host.
    local instance_count
    instance_count=$(RUST_LOG=off "$BINARY" list --json 2>/dev/null | grep -cE '"state": "(running|stopped)"' || true)

    if [[ "$instance_count" -gt 0 ]]; then
        if echo "$HARNESS_OUT" | grep -qE "^${INSTANCE} "; then
            fail "destroyed instance no longer in list" "still present: $HARNESS_OUT"
        else
            pass "destroyed instance no longer in list ($instance_count other(s) present)"
        fi
        return
    fi

    if echo "$HARNESS_OUT" | grep -q "No instances found"; then
        pass "list shows empty-state message"
    else
        fail "list shows empty-state message" "got: $HARNESS_OUT"
    fi
}

test_status_stopped() {
    echo ""
    echo "=== Phase: status (stopped) ==="

    if coop status "$INSTANCE" 2>/dev/null; then
        if echo "$HARNESS_OUT" | grep -qi "stopped\|not running"; then
            pass "status reports stopped"
        else
            pass "status exits 0 after stop (output: $HARNESS_OUT)"
        fi
    else
        # Non-zero exit on stopped instance is acceptable
        pass "status returns non-zero for stopped instance"
    fi

    # Status list should still show the instance
    if coop status; then
        if echo "$HARNESS_OUT" | grep -q "$INSTANCE"; then
            pass "stopped instance appears in status list"
        else
            fail "stopped instance appears in status list" "got: $HARNESS_OUT"
        fi

        if sed -n '/^Stopped$/,$p' <<<"$HARNESS_OUT" | grep -E "^${INSTANCE}[[:space:]]" >/dev/null; then
            pass "status list shows stopped state"
        else
            fail "status list shows stopped state" "got: $HARNESS_OUT"
        fi
    else
        fail "status list exits 0" "exit code: $?"
    fi
}

test_resize_disk_size() {
    echo ""
    echo "=== Phase: resize updates disk size ==="

    local old_bytes old_disk old_fs_bytes
    if ! old_bytes=$(host_disk_bytes "$INSTANCE"); then
        fail "inspect disk before resize" "host image size unavailable"
        return
    fi
    old_disk=$((old_bytes / 1073741824))
    if [[ $(uname -s) == Linux ]] &&
        ! old_fs_bytes=$(host_ext4_bytes "$INSTANCE"); then
        fail "inspect ext4 before stopped resize" "dumpe2fs failed"
        return
    fi

    if coop resize "$INSTANCE" --size 1GB; then
        fail "resize rejects decimal GB suffix" "accepted 1GB"
    elif [[ "$HARNESS_ERR" == *"invalid value '1GB'"* ]]; then
        pass "resize rejects decimal GB suffix"
    else
        fail "resize rejects decimal GB suffix" "wrong failure: $HARNESS_ERR"
    fi
    if coop resize "$INSTANCE" --size "${old_disk}GiB"; then
        pass "resize accepts explicit GiB suffix"
    else
        fail "resize accepts explicit GiB suffix" "stderr: $HARNESS_ERR"
        return
    fi

    # Resize by +1G while stopped
    if coop resize "$INSTANCE" --size +1G; then
        pass "resize +1G exits 0"
    else
        fail "resize +1G exits 0" "exit code: $?"
        return
    fi

    local new_disk
    if new_disk=$(host_disk_bytes "$INSTANCE"); then
        local expected_disk=$((old_bytes + 1073741824))
        if [[ "$new_disk" -eq "$expected_disk" ]]; then
            pass "disk grew by 1 GiB"
        else
            fail "disk grew by 1 GiB" \
                "expected $expected_disk bytes, got $new_disk bytes"
        fi
    else
        fail "inspect disk after resize" "host image size unavailable"
    fi
    if coop status "$INSTANCE" --json &&
        [[ "$HARNESS_OUT" == *'"state": "stopped"'* ]]; then
        pass "resize preserves stopped state"
    else
        fail "resize preserves stopped state" "status=$HARNESS_OUT stderr=$HARNESS_ERR"
    fi
    if [[ $(uname -s) == Linux ]]; then
        local new_fs_bytes
        if new_fs_bytes=$(host_ext4_bytes "$INSTANCE") &&
            [[ "$new_fs_bytes" -gt "$old_fs_bytes" ]] &&
            coop status "$INSTANCE" --json &&
            [[ "$HARNESS_OUT" == *'"state": "stopped"'* ]] &&
            [[ "$HARNESS_OUT" == *'"disk_growth_pending": false'* ]]; then
            pass "stopped Firecracker resize grows ext4 and restores stopped state"
        else
            fail "stopped Firecracker resize grows ext4 and restores stopped state" \
                "ext4 before=$old_fs_bytes after=$new_fs_bytes status=$HARNESS_OUT stderr=$HARNESS_ERR"
        fi
    fi
}

test_resize_retry_firecracker() {
    echo ""
    echo "=== Phase: Firecracker disk resize retry ==="
    if [[ $(uname -s) != Linux ]]; then
        skip "Firecracker disk resize retry" "Linux only"
        return
    fi

    local data_dir="$HOME/.coop"
    local rootfs="$data_dir/instances/$INSTANCE/rootfs.ext4"
    local current_bytes target_gib target_bytes before_bytes after_bytes
    if ! current_bytes=$(stat -c %s "$rootfs"); then
        fail "inspect Firecracker image before retry" "stat failed"
        return
    fi
    target_gib=$((current_bytes / 1073741824 + 1))
    target_bytes=$((target_gib * 1073741824))

    # Leave the image at the target length without growing ext4, as an
    # interrupted host extension would. The public retry must record intent.
    if ! sudo -n "$BINARY" __disk-op truncate "$data_dir" "$rootfs" "$target_gib"; then
        fail "extend Firecracker image for retry" "privileged truncate failed"
        return
    fi
    if ! before_bytes=$(sudo -n dumpe2fs -h "$rootfs" 2>/dev/null |
        awk '/^Block count:/ { count = $3 } /^Block size:/ { size = $3 } END { if (!count || !size) exit 1; printf "%.0f", count * size }'); then
        fail "inspect Firecracker filesystem before retry" "dumpe2fs failed"
        return
    fi
    if [[ "$before_bytes" -ge "$target_bytes" ]]; then
        fail "retry fixture has a smaller filesystem" "fs=$before_bytes image=$target_bytes"
        return
    fi

    local grow_started_ms grow_finished_ms
    grow_started_ms=$(date +%s%3N)
    if ! coop resize "$INSTANCE" --size "${target_gib}GiB"; then
        fail "same-size Firecracker resize retry exits 0" "stderr: $HARNESS_ERR"
        return
    fi
    grow_finished_ms=$(date +%s%3N)
    if ! coop status "$INSTANCE" --json ||
        [[ "$HARNESS_OUT" != *'"disk_growth_pending": false'* ]] ||
        [[ "$HARNESS_OUT" != *'"state": "stopped"'* ]]; then
        fail "same-size retry completes growth and stops" "status=$HARNESS_OUT"
        return
    fi
    if ! coop start "$INSTANCE" --no-agents; then
        fail "boot after completed Firecracker growth" "stderr=$HARNESS_ERR"
        return
    fi
    echo "Firecracker real-grow resize: $((grow_finished_ms - grow_started_ms)) ms"
    if ! guest_exec sh -c 'test "$(findmnt -n -o FSTYPE --mountpoint /)" = ext4 &&
        test "$(findmnt -n -o MAJ:MIN --mountpoint /)" = "$(lsblk -dn -o MAJ:MIN /dev/vda)" &&
        test "$(sudo -n blockdev --getsize64 /dev/vda)" -gt "$(df -B1 --output=size / | tail -n 1)"'; then
        fail "guest sees ext4 on enlarged /dev/vda" "stderr=$(guest_stderr)"
    else
        pass "guest sees ext4 on enlarged /dev/vda"
    fi
    if ! coop status "$INSTANCE" --json ||
        [[ "$HARNESS_OUT" != *'"disk_growth_pending": false'* ]]; then
        fail "successful guest grow clears pending intent" "status=$HARNESS_OUT"
    else
        pass "successful guest grow clears pending intent"
    fi
    if ! guest_exec sudo -n mv /usr/sbin/resize2fs /usr/sbin/resize2fs.coop-test; then
        fail "stage missing resize2fs recovery test" "stderr=$(guest_stderr)"
        return
    fi
    if ! coop stop "$INSTANCE"; then
        fail "stop after pending Firecracker grow" "stderr=$HARNESS_ERR"
        return
    fi
    if ! after_bytes=$(sudo -n dumpe2fs -h "$rootfs" 2>/dev/null |
        awk '/^Block count:/ { count = $3 } /^Block size:/ { size = $3 } END { if (!count || !size) exit 1; printf "%.0f", count * size }'); then
        fail "inspect Firecracker filesystem after retry" "dumpe2fs failed"
        return
    fi
    if [[ "$after_bytes" == "$target_bytes" ]]; then
        pass "boot after same-size retry grows the ext4 filesystem"
    else
        fail "boot after same-size retry grows the ext4 filesystem" \
            "fs=$after_bytes image=$target_bytes"
    fi

    # An older image without the tool must leave the VM usable for a recovery
    # shell, retain intent, and complete on a later no-op retry.
    if coop resize "$INSTANCE" --size "${target_gib}GiB"; then
        fail "missing resize2fs blocks resize" "resize unexpectedly succeeded"
        return
    elif [[ "$HARNESS_ERR" == *"resize2fs is missing"* ]] &&
        coop status "$INSTANCE" --json &&
        [[ "$HARNESS_OUT" == *'"state": "running"'* ]] &&
        [[ "$HARNESS_OUT" == *'"disk_growth_pending": true'* ]]; then
        pass "missing resize2fs leaves running recovery shell and pending growth"
    else
        fail "missing resize2fs leaves running recovery shell and pending growth" \
            "status=$HARNESS_OUT stderr=$HARNESS_ERR"
        return
    fi
    if ! guest_exec sudo -n mv /usr/sbin/resize2fs.coop-test /usr/sbin/resize2fs ||
        ! coop stop "$INSTANCE"; then
        fail "restore guest resize2fs before retry" "stderr=$(guest_stderr) $HARNESS_ERR"
        return
    fi
    if coop_fails commit "$INSTANCE" --image "${INSTANCE}-pending-grow" &&
        [[ "$HARNESS_ERR" == *"disk growth pending"* ]]; then
        pass "commit rejects a disk with pending growth"
    else
        fail "commit rejects a disk with pending growth" "$HARNESS_ERR"
    fi
    local noop_started_ms noop_finished_ms
    noop_started_ms=$(date +%s%3N)
    if ! coop resize "$INSTANCE" --size "${target_gib}GiB" --start; then
        fail "same-size guest grow is idempotent" "stderr=$HARNESS_ERR"
        return
    fi
    noop_finished_ms=$(date +%s%3N)
    echo "Firecracker no-op grow resize: $((noop_finished_ms - noop_started_ms)) ms"
    if coop status "$INSTANCE" --json &&
        [[ "$HARNESS_OUT" == *'"disk_growth_pending": false'* ]]; then
        pass "same-size guest grow clears intent without changing ext4"
    else
        fail "same-size guest grow clears intent without changing ext4" \
            "status=$HARNESS_OUT stderr=$HARNESS_ERR"
    fi
    if ! coop stop "$INSTANCE"; then
        fail "stop after no-op guest grow" "stderr=$HARNESS_ERR"
        return
    fi
    local baseline_started_ms baseline_finished_ms baseline_ms
    baseline_started_ms=$(date +%s%3N)
    if ! coop start "$INSTANCE" --no-agents; then
        fail "measure normal Firecracker boot after growth" "$HARNESS_ERR"
        return
    fi
    baseline_finished_ms=$(date +%s%3N)
    baseline_ms=$((baseline_finished_ms - baseline_started_ms))
    echo "Firecracker normal boot: $baseline_ms ms"
    echo "Firecracker real-grow resize duration: $((grow_finished_ms - grow_started_ms)) ms"
    echo "Firecracker no-op grow added boot time: $((noop_finished_ms - noop_started_ms - baseline_ms)) ms"
    if ! coop stop "$INSTANCE"; then
        fail "stop after normal boot timing" "stderr=$HARNESS_ERR"
    fi
}

test_resize_disk_start() {
    echo ""
    echo "=== Phase: disk-only resize starts the instance ==="

    if coop resize "$INSTANCE" --size +1G --start; then
        pass "disk-only resize --start exits 0"
    else
        fail "disk-only resize --start exits 0" "exit code: $?"
        return
    fi

    if coop status "$INSTANCE" 2>/dev/null &&
        [[ "$HARNESS_OUT" == *"running"* || "$HARNESS_OUT" == *"Running"* ]]; then
        pass "instance is running after disk-only resize --start"
        if [[ $(uname -s) == Darwin ]]; then
            local disk_bytes
            if disk_bytes=$(host_disk_bytes "$INSTANCE") &&
                [[ "$HARNESS_OUT" == *"Disk: "*" ($disk_bytes bytes)"* ]]; then
                pass "status reflects resized disk"
            else
                fail "status reflects resized disk" "status does not match host image size"
            fi
        fi
    else
        fail "instance is running after disk-only resize --start" \
            "status unavailable for running instance"
    fi

    if [[ $(uname -s) == Linux ]]; then
        local boot_state="$HOME/.coop/instances/$INSTANCE/agent-boot-state"
        if [[ $(cat "$boot_state" 2>/dev/null) == disabled ]]; then
            pass "resize --start records skipped agent bootstrap"
        else
            fail "resize --start records skipped agent bootstrap" "state unavailable"
            return
        fi
        if ! guest_exec sh -c 'printf running-resize > ~/coop-resize-sentinel'; then
            fail "seed running resize sentinel" "stderr=$(guest_stderr)"
            return
        fi
        local boot_id_before boot_id_after
        if ! boot_id_before=$(guest_exec cat /proc/sys/kernel/random/boot_id); then
            fail "read running VM boot ID before rejected shrink" "stderr=$(guest_stderr)"
            return
        fi
        local restore_marker="$HOME/.coop/instances/$INSTANCE/restore-intent.json"
        (umask 077; printf 'invalid restore intent\n' >"$restore_marker")
        local restore_guard_error=""
        if coop_fails resize "$INSTANCE" --size +1G; then
            restore_guard_error=$HARNESS_ERR
        fi
        rm -- "$restore_marker"
        if [[ "$restore_guard_error" == *"Failed to parse"* ]] &&
            boot_id_after=$(guest_exec cat /proc/sys/kernel/random/boot_id) &&
            [[ "$boot_id_before" == "$boot_id_after" ]]; then
            pass "incomplete restore blocks resize before stopping a running VM"
        else
            fail "incomplete restore blocks resize before stopping a running VM" \
                "stderr=$restore_guard_error guest=$(guest_stderr)"
            return
        fi
        if coop_fails resize "$INSTANCE" --size 1G &&
            [[ "$HARNESS_ERR" == *"Shrinking is not supported"* ]] &&
            coop status "$INSTANCE" --json &&
            [[ "$HARNESS_OUT" == *'"state": "running"'* ]] &&
            boot_id_after=$(guest_exec cat /proc/sys/kernel/random/boot_id) &&
            [[ "$boot_id_before" == "$boot_id_after" ]]; then
            pass "rejected shrink leaves a running VM untouched"
        else
            fail "rejected shrink leaves a running VM untouched" \
                "status=$HARNESS_OUT stderr=$HARNESS_ERR"
            return
        fi
        local guest_fs_before guest_fs_after
        if ! guest_fs_before=$(guest_exec sh -c 'df -B1 --output=size / | tail -n 1'); then
            fail "read ext4 capacity before running resize" "stderr=$(guest_stderr)"
            return
        fi
        local maintenance_cfg="$tmpdir/resize-maintenance.toml"
        local maintenance_file="$tmpdir/resize-maintenance-source"
        printf 'maintenance-file\n' >"$maintenance_file"
        printf 'post_start = "touch /tmp/coop-resize-hook-ran"\n' >"$maintenance_cfg"
        cat "$SUITE_CONFIG" >>"$maintenance_cfg"
        cat >>"$maintenance_cfg" <<EOF
[[guest_files]]
source = "$maintenance_file"
destination = "~/coop-resize-maintenance-file"
EOF
        if coop --config "$maintenance_cfg" resize "$INSTANCE" --size +1G &&
            coop status "$INSTANCE" --json &&
            [[ "$HARNESS_OUT" == *'"state": "running"'* ]] &&
            [[ "$HARNESS_OUT" == *'"disk_growth_pending": false'* ]] &&
            guest_fs_after=$(guest_exec sh -c 'df -B1 --output=size / | tail -n 1') &&
            [[ "$guest_fs_after" -gt "$guest_fs_before" ]] &&
            [[ $(cat "$boot_state" 2>/dev/null) == disabled ]] &&
            guest_exec sh -c 'test ! -e /tmp/coop-resize-hook-ran &&
                test ! -e ~/coop-resize-maintenance-file' &&
            guest_exec sh -c 'test "$(cat ~/coop-resize-sentinel)" = running-resize'; then
            pass "running Firecracker resize grows ext4 without rerunning files or hooks"
        else
            fail "running Firecracker resize grows ext4 without rerunning files or hooks" \
                "status=$HARNESS_OUT stderr=$HARNESS_ERR guest=$(guest_stderr)"
            return
        fi
    fi

    if coop stop "$INSTANCE" >/dev/null 2>&1; then
        pass "stop after disk-only resize --start exits 0"
    else
        fail "stop after disk-only resize --start exits 0" "exit code: $?"
    fi
}

test_reconfigure() {
    echo ""
    echo "=== Phase: resize changes memory and vCPUs ==="

    # The instance is stopped here. Apply new mem/vcpu and boot in one
    # step (--start) so the result can be read back via `coop status`,
    # which needs a running VM on Firecracker. Values are small and safe
    # to boot on any host, and differ from the defaults so a no-op would
    # be caught.
    local want_vcpus=1
    local want_mem=2048

    if coop resize "$INSTANCE" --vcpus "$want_vcpus" --mem "$want_mem" --start; then
        pass "resize --vcpus/--mem --start exits 0"
    else
        fail "resize --vcpus/--mem --start exits 0" "exit code: $?"
        return
    fi

    # On Firecracker, `--start` routes through configure(), which must
    # preserve the freshly-written mem/vcpu instead of resetting them to
    # the global config — so this single check also exercises the
    # preserve-on-restart behavior. On Lima the values come from the
    # re-read lima.yaml via limactl.
    if ! coop status "$INSTANCE" 2>/dev/null; then
        fail "status after reconfigure" "status unavailable for running instance"
        return
    fi

    local got_vcpus got_mem
    got_vcpus=$(echo "$HARNESS_OUT" | sed -n 's/.*vCPUs: \([0-9][0-9]*\).*/\1/p' | head -1)
    got_mem=$(echo "$HARNESS_OUT" | sed -n 's/.*Memory: \([0-9][0-9]*\) MiB.*/\1/p' | head -1)

    if [[ "$got_vcpus" == "$want_vcpus" ]]; then
        pass "status reflects reconfigured vCPUs (${got_vcpus})"
    else
        fail "status reflects reconfigured vCPUs" "expected ${want_vcpus}, got ${got_vcpus}"
    fi

    if [[ "$got_mem" == "$want_mem" ]]; then
        pass "status reflects reconfigured memory (${got_mem} MiB)"
    else
        fail "status reflects reconfigured memory" "expected ${want_mem} MiB, got ${got_mem}"
    fi

    # A running combined resize takes the stop, resource update, guest grow,
    # and full restart path. The earlier --start case began stopped.
    want_mem=3072
    if coop resize "$INSTANCE" --size +1G --mem "$want_mem" &&
        coop status "$INSTANCE" --json &&
        [[ "$HARNESS_OUT" == *'"state": "running"'* ]] &&
        coop status "$INSTANCE" &&
        [[ "$HARNESS_OUT" == *"Memory: $want_mem MiB"* ]]; then
        pass "running combined disk and memory resize restores running state"
    else
        fail "running combined disk and memory resize restores running state" \
            "status=$HARNESS_OUT stderr=$HARNESS_ERR"
        return
    fi

    if [[ $(uname -s) == Linux ]]; then
        local boot_state="$HOME/.coop/instances/$INSTANCE/agent-boot-state"
        if [[ $(cat "$boot_state" 2>/dev/null) != disabled ]]; then
            fail "combined resize preserves skipped agent bootstrap" "state unavailable"
            return
        fi
        rm -- "$boot_state"
        if coop resize "$INSTANCE" --mem "$want_mem" &&
            [[ "$HARNESS_ERR" == *"predates recorded agent boot state"* ]] &&
            [[ $(cat "$boot_state" 2>/dev/null) == disabled ]] &&
            coop status "$INSTANCE" --json &&
            [[ "$HARNESS_OUT" == *'"state": "running"'* ]]; then
            pass "legacy running resize defaults to no agent bootstrap"
        else
            fail "legacy running resize defaults to no agent bootstrap" \
                "status=$HARNESS_OUT stderr=$HARNESS_ERR"
            return
        fi
    fi

    # Return the instance to a stopped state for the phases that follow
    # (commit/restore/restart all expect it stopped).
    if coop stop "$INSTANCE" >/dev/null 2>&1; then
        pass "stop after reconfigure exits 0"
    else
        fail "stop after reconfigure exits 0" "exit code: $?"
        return
    fi

    # A normal start with agent bootstrap records that choice. A running
    # machine-only resize must preserve it across the automatic restart.
    if [[ $(uname -s) == Linux ]]; then
        local boot_state="$HOME/.coop/instances/$INSTANCE/agent-boot-state"
        if coop start "$INSTANCE" &&
            [[ $(cat "$boot_state" 2>/dev/null) == enabled ]] &&
            coop resize "$INSTANCE" --mem "$want_mem" &&
            [[ $(cat "$boot_state" 2>/dev/null) == enabled ]] &&
            coop status "$INSTANCE" --json &&
            [[ "$HARNESS_OUT" == *'"state": "running"'* ]]; then
            pass "running machine resize preserves enabled agent bootstrap"
        else
            fail "running machine resize preserves enabled agent bootstrap" \
                "status=$HARNESS_OUT stderr=$HARNESS_ERR"
            return
        fi
        if ! coop stop "$INSTANCE"; then
            fail "stop after enabled-agent resize" "stderr=$HARNESS_ERR"
        fi
    fi
}

test_commit_restore() {
    echo ""
    echo "=== Phase: commit + restore ==="

    # The instance is stopped from earlier phases. commit/restore both
    # require a stopped instance for filesystem consistency.
    local snap="snap-$$"

    # Seed a sentinel into the guest home directory and capture the
    # instance's Guest IP before any commit/restore. The home dir lives on
    # the rootfs that commit/restore swaps, so the sentinel round-trips with
    # the disk: baking "committed" into the image now lets a later read prove
    # restore brought the committed bytes back (not a default or wrong disk).
    # The IP is captured so we can later assert it survived the disk swap.
    local ip_before=""
    if coop start "$INSTANCE" --no-agents >/dev/null 2>&1; then
        if guest_exec sh -c 'echo committed > ~/sentinel'; then
            pass "seed sentinel into guest before commit"
        else
            fail "seed sentinel into guest before commit" "stderr: $(guest_stderr)"
        fi
        if coop status "$INSTANCE" 2>/dev/null; then
            ip_before=$(echo "$HARNESS_OUT" | sed -n 's/.*Guest IP: \([0-9.][0-9.]*\).*/\1/p' | head -1)
        fi
        if [[ "$(uname -s)" == Linux ]]; then
            if guest_exec sudo systemctl disable coop-vsock-ssh.socket; then
                pass "disable guest vsock listener before commit"
            else
                fail "disable guest vsock listener before commit" \
                    "stderr: $(guest_stderr)"
            fi
        fi
        coop stop "$INSTANCE" >/dev/null 2>&1 || true
    else
        fail "start instance to seed sentinel" "could not start instance"
    fi

    # Commit the stopped instance's filesystem as a new image.
    if coop commit "$INSTANCE" --image "$snap"; then
        pass "commit exits 0"
    else
        fail "commit exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi
    if python3 - "$HOME/.coop/images/$snap/template-config.json" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as config:
    assert json.load(config)["origin"] == "committed"
PY
    then
        pass "committed image records its origin"
    else
        fail "committed image records its origin" "template metadata lacks committed origin"
    fi

    # The committed image is an ordinary image — `coop images` lists it.
    if coop images && echo "$HARNESS_OUT" | grep -q "$snap"; then
        pass "images lists committed image '$snap'"
    else
        fail "images lists committed image '$snap'" "output: $HARNESS_OUT"
    fi

    # Firecracker commits snapshot a guest-mutable disk. The backend must
    # restore its canonical vsock units before capability metadata is
    # published; otherwise the disabled source above creates an image that
    # passes validation but cannot boot in the suite's vsock mode. Restore the
    # primary from that repaired image so its later lifecycle remains usable.
    if [[ "$(uname -s)" == Linux ]]; then
        if coop restore "$INSTANCE" --image "$snap"; then
            pass "commit repairs disabled vsock listener before publishing image metadata"
        else
            fail "commit repairs disabled vsock listener before publishing image metadata" \
                "stderr: $HARNESS_ERR"
        fi
    fi

    # Committing onto an existing name without --force is refused.
    if coop_fails commit "$INSTANCE" --image "$snap"; then
        pass "commit without --force refuses to overwrite"
        if echo "$HARNESS_ERR" | grep -qi "already exists\|--force"; then
            pass "overwrite error suggests --force"
        else
            fail "overwrite error suggests --force" "stderr: $HARNESS_ERR"
        fi
    else
        fail "commit without --force refuses to overwrite" "should have failed"
    fi

    # A failed forced commit must leave the old image and its capability
    # metadata paired and usable. Make listener repair fail deterministically
    # in the staged source by replacing the enablement directory with a file.
    if [[ "$(uname -s)" == Linux ]]; then
        local snap_disk="$HOME/.coop/images/$snap/rootfs-template.ext4"
        local snap_metadata="$HOME/.coop/images/$snap/template-config.json"
        local disk_before metadata_before
        disk_before=$(stat -c '%d:%i:%s' "$snap_disk")
        metadata_before=$(cksum "$snap_metadata")
        if coop start "$INSTANCE" --no-agents >/dev/null 2>&1 \
            && guest_exec sudo sh -c \
                'rm -rf /etc/systemd/system/sockets.target.wants && : > /etc/systemd/system/sockets.target.wants' \
            && coop stop "$INSTANCE" >/dev/null 2>&1; then
            if coop_fails commit "$INSTANCE" --image "$snap" --force; then
                pass "failed listener repair rejects forced commit"
            else
                fail "failed listener repair rejects forced commit" \
                    "commit unexpectedly succeeded"
            fi
            if [[ "$(stat -c '%d:%i:%s' "$snap_disk")" == "$disk_before" ]] \
                && [[ "$(cksum "$snap_metadata")" == "$metadata_before" ]]; then
                pass "failed forced commit preserves prior disk and metadata"
            else
                fail "failed forced commit preserves prior disk and metadata" \
                    "published image changed after repair failure"
            fi
            if coop restore "$INSTANCE" --image "$snap"; then
                pass "prior image remains usable after failed forced commit"
            else
                fail "prior image remains usable after failed forced commit" \
                    "stderr: $HARNESS_ERR"
            fi
        else
            fail "create forced-commit repair failure fixture" \
                "stderr: $(guest_stderr); coop: $HARNESS_ERR"
        fi
    fi

    # Exercise the narrow publication window after the repaired disk swap but
    # before metadata save. The incomplete marker must make both legacy and
    # vsock consumers reject the otherwise-present disk until a retry repairs
    # the image contract.
    if [[ "$(uname -s)" == Linux ]]; then
        local snap_metadata="$HOME/.coop/images/$snap/template-config.json"
        local publication_marker="$HOME/.coop/images/$snap/.publication-incomplete"
        if COOP_TEST_INJECT_COMMIT_METADATA_FAILURE=1 \
            coop_fails commit "$INSTANCE" --image "$snap" --force; then
            pass "post-swap metadata failure aborts forced commit"
        else
            fail "post-swap metadata failure aborts forced commit" \
                "commit unexpectedly succeeded"
        fi
        if [[ -f "$snap_metadata" && -f "$publication_marker" ]] \
            && coop_fails restore "$INSTANCE" --image "$snap" \
            && grep -qi "incomplete publication" <<<"$HARNESS_ERR"; then
            pass "incomplete publication cannot consume stale metadata"
        else
            fail "incomplete publication cannot consume stale metadata" \
                "metadata or marker state is wrong; stderr: $HARNESS_ERR"
        fi
    fi

    # --force overwrites the existing image and recovers an interrupted
    # publication on Linux.
    if coop commit "$INSTANCE" --image "$snap" --force; then
        pass "commit --force overwrites existing image"
    else
        fail "commit --force overwrites existing image" "exit code: $?; stderr: $HARNESS_ERR"
    fi

    # A committed image is an ordinary launchable base image. `coop up
    # --image <snap>` boots a brand-new instance from it, exercising the
    # TemplateConfig carry-over (guest_user/profiles/hashes) that cmd_commit
    # writes and `up` reads back — a path `restore` (same-instance disk swap)
    # never takes. A commit that wrote a broken template config would still
    # pass every restore assertion but fail here.
    local commit_inst="${INSTANCE}-from-commit"
    local commit_ws="$tmpdir/${commit_inst}-ws"
    mkdir -p "$commit_ws"
    if coop up "$commit_ws" --name "$commit_inst" --no-agents --image "$snap"; then
        STARTED_INSTANCES+=("$commit_inst")
        pass "up --image (committed snapshot) exits 0"

        if coop status "$commit_inst" && echo "$HARNESS_OUT" | grep -qi "running"; then
            pass "instance from committed image is running"
        else
            fail "instance from committed image is running" "status: $HARNESS_OUT"
        fi

        GUEST_INSTANCE="$commit_inst"
        local up_hostname up_sentinel
        up_hostname=$(guest_exec hostname) || up_hostname=""
        up_sentinel=$(coop_exec sh -c 'cat ~/sentinel') || up_sentinel=""
        unset GUEST_INSTANCE

        if [[ -n "$up_hostname" ]]; then
            pass "guest from committed image reachable via SSH"
        else
            fail "guest from committed image reachable via SSH" "no response"
        fi
        # The committed bytes carried through the up path, not just a boot.
        if [[ "$up_sentinel" == "committed" ]]; then
            pass "committed contents present in up --image instance"
        else
            fail "committed contents present in up --image instance" \
                "sentinel='$up_sentinel' (expected 'committed')"
        fi

        coop destroy "$commit_inst" >/dev/null 2>&1 || true
        untrack_instance "$commit_inst"
    else
        fail "up --image (committed snapshot) exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        coop destroy "$commit_inst" 2>/dev/null || true
        untrack_instance "$commit_inst"
    fi

    # Mutate the live disk before restoring, so the restore has something to
    # roll back. Without this the sentinel would still read "committed" even
    # if restore were a no-op; overwriting it first makes the post-restore
    # read a real discriminator.
    if coop start "$INSTANCE" --no-agents >/dev/null 2>&1; then
        if guest_exec sh -c 'echo modified > ~/sentinel'; then
            pass "mutate sentinel on live disk before restore"
        else
            fail "mutate sentinel on live disk before restore" "stderr: $(guest_stderr)"
        fi
        coop stop "$INSTANCE" >/dev/null 2>&1 || true
    else
        fail "start instance to mutate sentinel" "could not start instance"
    fi

    # Restore rolls the instance back to the committed image in place.
    if coop restore "$INSTANCE" --image "$snap"; then
        pass "restore exits 0"
    else
        fail "restore exits 0" "exit code: $?; stderr: $HARNESS_ERR"
    fi

    # Status lineage now tracks the restored image.
    if coop status "$INSTANCE" 2>/dev/null && echo "$HARNESS_OUT" | grep -q "$snap"; then
        pass "status shows restored image '$snap'"
    else
        fail "status shows restored image '$snap'" "output: $HARNESS_OUT"
    fi

    # Restoring a non-existent image fails with a clear message.
    if coop_fails restore "$INSTANCE" --image "no-such-image-$$"; then
        pass "restore rejects unknown image"
    else
        fail "restore rejects unknown image" "should have failed"
    fi

    # The central claim: a committed image is a usable image. Boot the
    # instance from the just-restored committed disk and confirm the guest
    # is reachable — this exercises the re-patched guest network and proves
    # the committed rootfs actually boots, not merely that it's listed.
    if coop start "$INSTANCE" --no-agents >/dev/null 2>&1; then
        if coop status "$INSTANCE" && echo "$HARNESS_OUT" | grep -qi "running"; then
            pass "instance boots from restored committed image"
        else
            fail "instance boots from restored committed image" "status: $HARNESS_OUT"
        fi

        # Identity: the Guest IP must survive the disk swap. The IP is
        # derived from the instance index, so this guards against a future
        # restore that reassigns the index/IP instead of swapping only the
        # disk (restore's contract is name/index/IP/workspace unchanged).
        # Firecracker status surfaces the IP; Lima status does not, so the
        # compare degrades to a skip there rather than a spurious failure.
        local ip_after=""
        if coop status "$INSTANCE" 2>/dev/null; then
            ip_after=$(echo "$HARNESS_OUT" | sed -n 's/.*Guest IP: \([0-9.][0-9.]*\).*/\1/p' | head -1)
        fi
        if [[ -z "$ip_before" || -z "$ip_after" ]]; then
            skip "guest IP preserved across restore" "status does not surface Guest IP"
        elif [[ "$ip_before" == "$ip_after" ]]; then
            pass "guest IP preserved across restore ($ip_after)"
        else
            fail "guest IP preserved across restore" "before=$ip_before after=$ip_after"
        fi

        GUEST_INSTANCE="$INSTANCE"
        local snap_hostname restored_sentinel
        snap_hostname=$(guest_exec hostname) || snap_hostname=""
        restored_sentinel=$(coop_exec sh -c 'cat ~/sentinel') || restored_sentinel=""
        unset GUEST_INSTANCE
        if [[ -n "$snap_hostname" ]]; then
            pass "guest reachable after restore from committed image"
        else
            fail "guest reachable after restore from committed image" "no response"
        fi

        # Content fidelity: the restored disk carries the *committed* bytes,
        # not the "modified" overwrite from before the restore. This is the
        # assertion that distinguishes a working disk swap from a no-op or a
        # wrong-disk swap that still boots and answers hostname.
        if [[ "$restored_sentinel" == "committed" ]]; then
            pass "restore brings back committed contents"
        else
            fail "restore brings back committed contents" \
                "sentinel='$restored_sentinel' (expected 'committed')"
        fi

        # Association: the workspace mapping survived the disk swap, so
        # /workspace is present and reachable after restore.
        if coop exec "$INSTANCE" -- test -d /workspace; then
            pass "workspace association preserved across restore"
        else
            fail "workspace association preserved across restore" "/workspace missing after restore"
        fi

        # commit/restore on a running instance must be refused.
        if coop_fails commit "$INSTANCE" --image "$snap-live"; then
            pass "commit refuses a running instance"
            if echo "$HARNESS_ERR" | grep -qi "running\|stop"; then
                pass "commit error tells the user to stop first"
            else
                fail "commit error tells the user to stop first" "stderr: $HARNESS_ERR"
            fi
        else
            fail "commit refuses a running instance" "should have failed"
            coop images --delete "$snap-live" 2>/dev/null || true
        fi

        coop stop "$INSTANCE" >/dev/null 2>&1 || true
    else
        skip "instance boots from restored committed image" "could not start instance"
    fi

    # Roll lineage back to the default image before deleting the snapshot,
    # so the instance isn't left pointing at a deleted image for the
    # restart/destroy phases that follow.
    if coop restore "$INSTANCE" --image default; then
        pass "restore back to default image exits 0"
    else
        fail "restore back to default image exits 0" "exit code: $?; stderr: $HARNESS_ERR"
    fi

    # Clean up the committed image.
    if coop images --delete "$snap"; then
        pass "delete committed image exits 0"
    else
        fail "delete committed image exits 0" "exit code: $?"
    fi
}

test_restart_stopped() {
    echo ""
    echo "=== Phase: restart stopped instance ==="

    # Seed a stopped Lima VM with a persisted graphical display so this test
    # proves the restart path repairs it instead of preserving a headless value.
    if [[ "$(uname -s)" == "Darwin" ]]; then
        local display=""
        if limactl edit --tty=false --set '.video.display="default"' "coop-$INSTANCE" \
                >/dev/null \
            && display=$(lima_display) \
            && [[ "$display" == "default" ]]; then
            pass "restart fixture enables Lima display"
        else
            fail "restart fixture enables Lima display" \
                "video.display=${display:-missing}"
            echo "FATAL: could not prepare graphical Lima restart fixture"
            exit 1
        fi
    fi

    # Restart the stopped instance (was stopped in previous phase)
    if coop start "$INSTANCE" --no-agents; then
        pass "restart stopped instance exits 0"
    else
        fail "restart stopped instance exits 0" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        echo "FATAL: restart failed, cannot continue"
        exit 1
    fi
    assert_lima_headless "after restart"

    # Verify it's running again
    if coop status "$INSTANCE"; then
        if echo "$HARNESS_OUT" | grep -qi "running"; then
            pass "restarted instance is running"
        else
            fail "restarted instance is running" "got: $HARNESS_OUT"
        fi
    else
        fail "status after restart exits 0" "exit code: $?"
    fi

    # Verify workspace survived the stop/start cycle
    if coop exec "$INSTANCE" -- test -d /workspace; then
        pass "workspace persists across restart"
    else
        fail "workspace persists across restart" "exit code: $?"
    fi

    # Verify duplicate start of running instance is rejected
    if coop_fails start "$INSTANCE" --no-agents; then
        pass "rejects start of already-running instance"
    else
        fail "rejects start of already-running instance" "should have failed"
    fi

    # Stop again for subsequent phases
    coop stop "$INSTANCE" || true
}

test_restart_rejects_ignored_flags() {
    echo ""
    echo "=== Phase: restart rejects ignored flags ==="

    # Instance is stopped from previous phase. Restarting with a --workspace
    # that does not match the named instance's restart key should fail with a
    # clear error instead of silently ignoring it.

    local mount_dir
    mount_dir=$(mktemp -d)

    if coop_fails start "$INSTANCE" --no-agents --workspace "$mount_dir"; then
        pass "restart with --workspace rejected"
    else
        fail "restart with --workspace rejected" "should have failed"
        coop stop "$INSTANCE" 2>/dev/null || true
    fi

    if echo "$HARNESS_ERR" | grep -qi "already exists\|ignored on restart\|destroy"; then
        pass "error message suggests destroy first"
    else
        fail "error message suggests destroy first" "stderr: $HARNESS_ERR"
    fi

    # Creation-time flags no longer exist on `coop start`; clap rejects them as
    # unknown arguments. (`--mount`, `--git-repo`, `--vcpus`, `--mem`, `--disk`,
    # `--image`, `--exclude-git`, `--profile` all live on `coop up`.)
    local flag
    for flag in "--mount $mount_dir" "--disk 20" "--vcpus 4" --exclude-git; do
        # shellcheck disable=SC2086
        if coop_fails start "$INSTANCE" --no-agents $flag; then
            pass "start ${flag%% *} rejected by clap"
        else
            fail "start ${flag%% *} rejected by clap" "should have failed"
            coop stop "$INSTANCE" 2>/dev/null || true
        fi
    done

    # Plain restart (no conflicting flags) should still work
    if coop start "$INSTANCE" --no-agents; then
        pass "restart without flags still works"
    else
        fail "restart without flags still works" "exit code: $?"
    fi

    # Stop again for the destroy phase
    coop stop "$INSTANCE" || true
    rm -rf "$mount_dir"
}

test_restore_reprovision() {
    echo ""
    echo "=== Phase: restore --reprovision ==="

    # This phase asserts the distinction between `restore --reprovision` and a
    # plain `restore` + `start`: both replace the disk, but only --reprovision
    # re-runs the first-boot provisioning, so only it puts /workspace back and
    # re-runs the agent bootstrap. Four discriminators are seeded first:
    #   * a guest-home sentinel, which must be GONE (the disk really was wiped)
    #   * a host-side workspace marker, which must be PRESENT in /workspace
    #     (the workspace was re-synced, not merely left blank). This is the
    #     FirstBoot-vs-Restart discriminator: BootMode::Restart skips the sync.
    #   * COOP_TEST_GUEST_ENV, set at `up` time, which must survive (the
    #     persisted guest_env.json was replayed, not lost with the disk)
    #   * a sentinel key in ~/.claude/settings.json, which must be GONE while
    #     the managed permissions block is back. Note what this does and does
    #     not prove: write_managed_claude_settings and seed_claude_onboarding
    #     run on EVERY boot (src/backend.rs, outside the BootMode::FirstBoot
    #     gate), so their output does not distinguish FirstBoot from Restart —
    #     it only proves bootstrap_agents ran at all against the blank disk,
    #     which a wiped ~/.claude would otherwise not show. The FirstBoot-only
    #     work is the marketplace/plugin/MCP install, and this phase cannot
    #     assert it: the main flow reads the developer's own
    #     ~/.coop/config.toml, which carries no marketplaces, plugins or MCP
    #     servers, so compute_plugin_delta has nothing to install. The
    #     --full-only test_local_marketplace phase covers that path with its
    #     own instance and stub-claude image.
    #
    # The previous phase ends with `coop stop "$INSTANCE"` ("Stop again for the
    # destroy phase", from before this phase was inserted between them), so the
    # instance is STOPPED here. Neither `coop shell` nor `coop exec` auto-starts
    # — both go through resolve_running, which bails "is not running" — so
    # every guest-side seed and assertion below needs it up first.
    #
    # Probe before starting rather than starting unconditionally: `coop start`
    # is not idempotent (find_stopped_instance bails "already running"), and the
    # previous phase's trailing stop is `|| true`. A transient stop failure
    # there would otherwise make this guard fail and skip the whole phase.
    if coop status "$INSTANCE" && echo "$HARNESS_OUT" | grep -qi "running"; then
        pass "instance is up before reprovision seeding"
    elif coop start "$INSTANCE" --no-agents; then
        pass "start instance before reprovision seeding"
    else
        fail "start instance before reprovision seeding" \
            "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi

    local ip_before=""
    if guest_exec sh -c 'echo pre-reprovision > ~/sentinel'; then
        pass "seed guest sentinel before reprovision"
    else
        fail "seed guest sentinel before reprovision" "stderr: $(guest_stderr)"
    fi

    local claude_seed='mkdir -p ~/.claude && printf "%s" '
    claude_seed+='"{\"enabledPlugins\":{\"reprovision-sentinel@m\":true}}" '
    claude_seed+='> ~/.claude/settings.json'
    if coop_exec sh -c "$claude_seed"; then
        pass "seed claude settings sentinel before reprovision"
    else
        fail "seed claude settings sentinel before reprovision" "stderr: $(guest_stderr)"
    fi

    # Written on the host, so only a real workspace re-sync can put it in the
    # guest — it has never been inside the VM.
    echo "reprovisioned" > "$tmpdir/primary-ws/reprovision-marker"

    if coop status "$INSTANCE" 2>/dev/null; then
        ip_before=$(echo "$HARNESS_OUT" | sed -n 's/.*Guest IP: \([0-9.][0-9.]*\).*/\1/p' | head -1)
    fi

    # An unknown image is rejected before anything is destroyed.
    if coop_fails restore "$INSTANCE" --reprovision -y --image "no-such-image-$$"; then
        pass "restore --reprovision rejects unknown image"
    else
        fail "restore --reprovision rejects unknown image" "should have failed"
    fi

    # The instance must be untouched by that rejection — still running.
    if coop status "$INSTANCE" && echo "$HARNESS_OUT" | grep -qi "running"; then
        pass "rejected reprovision leaves the instance running"
    else
        fail "rejected reprovision leaves the instance running" "status: $HARNESS_OUT"
    fi

    # Without -y and without a TTY, `prompt::confirm` short-circuits to false,
    # so a scripted reprovision must refuse rather than silently wipe the guest.
    if coop_fails restore "$INSTANCE" --reprovision; then
        pass "reprovision without -y refuses off a TTY"
        if echo "$HARNESS_ERR" | grep -q -- "-y"; then
            pass "non-interactive refusal names -y"
        else
            fail "non-interactive refusal names -y" "stderr: $HARNESS_ERR"
        fi
    else
        fail "reprovision without -y refuses off a TTY" "should have failed"
    fi

    # The refusal must be inert: the guest sentinel is still there.
    if [[ "$(coop_exec sh -c 'cat ~/sentinel 2>/dev/null')" == "pre-reprovision" ]]; then
        pass "refused reprovision leaves the guest untouched"
    else
        fail "refused reprovision leaves the guest untouched" "sentinel changed"
    fi

    # Grow the disk first, so the reprovision has a non-template size to carry
    # across the swap. `restore_disk` copies the template, which is smaller,
    # so a reprovision that skipped the re-grow would shrink the instance back.
    local disk_before=""
    if coop stop "$INSTANCE"; then
        pass "stop before disk grow exits 0"
    else
        fail "stop before disk grow exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi
    if coop resize "$INSTANCE" --size +1G; then
        pass "grow disk before reprovision exits 0"
        if ! disk_before=$(host_disk_bytes "$INSTANCE"); then
            fail "inspect disk before reprovision" "host image size unavailable"
            return
        fi
    else
        fail "grow disk before reprovision exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi
    # Not `|| true`: a failed restart silently sends the reprovision down the
    # already-stopped branch instead of the running one, and the phase would
    # still report green while testing the wrong path.
    if coop start "$INSTANCE" --no-agents; then
        pass "restart before reprovision exits 0"
    else
        fail "restart before reprovision exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi

    # The guest root filesystem size *after* the grow, so the comparison below
    # isolates what the reprovision did to it rather than folding in the resize.
    # 1K blocks; empty when df is unavailable.
    local guest_fs_before=""
    guest_fs_before=$(coop_exec sh -c "df -Pk / | awk 'NR==2 {print \$2}'") || guest_fs_before=""

    # Install the `coop-<name>` SSH alias so the reprovision has one to
    # refresh. `provision_first_boot` calls `refresh_ssh_config_if_present`,
    # which is gated on the marker block existing (workspace.rs), and
    # test_ssh_config ran `--clean` long before this phase — so without this
    # the call is a no-op and nothing covers it.
    #
    # Then deliberately break the block's selected transport. Relying on an
    # endpoint changing by itself only works on Lima; Firecracker's TCP and
    # vsock endpoints are stable across stop/start. Pointing either the TCP
    # Port or the ProxyCommand guest port at 1 makes the post-reprovision
    # connection succeed only if refresh rewrites the block.
    local ssh_alias_seeded=""
    if coop ssh-config "$INSTANCE"; then
        ssh_alias_seeded=1
        pass "install coop-$INSTANCE alias before reprovision"
        # Exits non-zero unless it rewrote exactly one transport line inside
        # this instance's block, so a marker-format change cannot leave the
        # assertion below silently vacuous.
        if python3 - "$HOME/.ssh/config" "coop-$INSTANCE" <<'PYEOF'
import re, sys
path, host = sys.argv[1], sys.argv[2]
with open(path) as f:
    lines = f.readlines()
out, inside, staled = [], False, 0
for line in lines:
    if line.strip() == f"# coop START {host}":
        inside = True
    elif line.strip() == "# coop END":
        inside = False
    elif inside:
        line = line.rstrip("\n")
        line, port_n = re.subn(r"^(\s*)Port\s+\d+\s*$", r"\1Port 1", line)
        line, proxy_n = re.subn(r"(--port)\s+\d+\s*$", r"\1 1", line)
        line += "\n"
        staled += port_n + proxy_n
    out.append(line)
if staled != 1:
    sys.exit(f"expected exactly one transport line in the {host} block, rewrote {staled}")
with open(path, "w") as f:
    f.writelines(out)
PYEOF
        then
            pass "staled the coop-$INSTANCE alias transport before reprovision"
        else
            fail "staled the coop-$INSTANCE alias transport before reprovision" \
                "could not rewrite a transport line; the assertion below would be vacuous"
            ssh_alias_seeded=""
        fi
    else
        fail "install coop-$INSTANCE alias before reprovision" "stderr: $HARNESS_ERR"
    fi

    # No `--no-agents`: it skips `bootstrap_agents` entirely, which is half of
    # what distinguishes --reprovision from a plain restore + start (BootMode::Restart
    # re-merges settings but does not reinstall plugins or MCP servers). The
    # claude settings assertions below depend on it having run.
    if coop restore "$INSTANCE" --reprovision -y; then
        pass "restore --reprovision exits 0"
    else
        fail "restore --reprovision exits 0" "exit code: $?; stderr: $HARNESS_ERR"
        return
    fi

    # Unlike a plain `restore` (which leaves the instance stopped), --reprovision brings
    # it back up as part of the same command.
    if coop status "$INSTANCE" && echo "$HARNESS_OUT" | grep -qi "running"; then
        pass "reprovision leaves the instance running"
    else
        fail "reprovision leaves the instance running" "status: $HARNESS_OUT"
        return
    fi

    local sentinel_after ws_marker env_after
    # A positive discriminator, not `cat ... 2>/dev/null`: the guest has to
    # answer "absent" for this to pass, so an unreachable guest or a changed
    # home directory reads as a failure rather than as a successful wipe.
    if ! sentinel_after=$(coop_exec sh -c 'test -e ~/sentinel && echo present || echo absent'); then
        fail "reprovision wipes guest filesystem state" \
            "guest unreachable after reprovision; stderr: $(guest_stderr)"
        return
    fi
    ws_marker=$(coop_exec sh -c 'cat /workspace/reprovision-marker 2>/dev/null') || ws_marker=""
    env_after=$(guest_exec printenv COOP_TEST_GUEST_ENV) || env_after=""

    # The disk was really replaced: guest-home state written before the
    # reprovision is gone.
    if [[ "$sentinel_after" == "absent" ]]; then
        pass "reprovision wipes guest filesystem state"
    else
        fail "reprovision wipes guest filesystem state" \
            "~/sentinel is '$sentinel_after' (expected 'absent')"
    fi

    # …and the workspace came back. This is the assertion `restore` + `start`
    # cannot satisfy: BootMode::Restart skips the workspace sync.
    if [[ "$ws_marker" == "reprovisioned" ]]; then
        pass "reprovision re-syncs the workspace from the host"
    else
        fail "reprovision re-syncs the workspace from the host" \
            "marker='$ws_marker' (expected 'reprovisioned')"
    fi

    # Persisted guest-env survived the wipe and was replayed into the new boot.
    if [[ "$env_after" == "hello-from-cli" ]]; then
        pass "reprovision preserves persisted guest env"
    else
        fail "reprovision preserves persisted guest env" \
            "COOP_TEST_GUEST_ENV='$env_after' (expected 'hello-from-cli')"
    fi

    # The agent-bootstrap half of provision_first_boot ran against the blank
    # disk: the managed settings are back, and the sentinel key seeded before
    # the wipe is not. This proves bootstrap_agents ran at all — on a wiped
    # disk ~/.claude/settings.json would otherwise be absent — but NOT that it
    # ran in FirstBoot mode: write_managed_claude_settings runs on every boot,
    # and test_claude_settings_merge asserts the same bypassPermissions grep
    # after a plain restart. The workspace re-sync above is the mode
    # discriminator.
    local claude_settings
    if claude_settings=$(coop_exec sh -c 'cat ~/.claude/settings.json'); then
        if echo "$claude_settings" | grep -q 'bypassPermissions'; then
            pass "reprovision re-runs the agent bootstrap"
        else
            fail "reprovision re-runs the agent bootstrap" \
                "managed permissions missing from settings.json: $claude_settings"
        fi
        if echo "$claude_settings" | grep -q 'reprovision-sentinel@m'; then
            fail "reprovision wipes agent state from the old disk" \
                "sentinel plugin survived the wipe: $claude_settings"
        else
            pass "reprovision wipes agent state from the old disk"
        fi
    else
        fail "reprovision re-runs the agent bootstrap" \
            "~/.claude/settings.json missing after reprovision; stderr: $(guest_stderr)"
    fi

    # `--env CLAUDE_CODE_OAUTH_TOKEN` persisted by the onboarding phase must
    # reach the bootstrap on the fresh disk too — the seed is gated on that
    # variable reaching the guest env, so the file's presence proves the replay
    # reached bootstrap_agents. seed_claude_onboarding also runs on every boot,
    # so like the settings check above this is not a FirstBoot discriminator.
    if coop_exec sh -c 'test -e ~/.claude.json'; then
        pass "reprovision replays the persisted token into the agent bootstrap"
    else
        fail "reprovision replays the persisted token into the agent bootstrap" \
            "~/.claude.json not seeded after reprovision; stderr: $(guest_stderr)"
    fi

    # Identity: the guest IP is derived from the instance index, so an
    # unchanged IP proves the reprovision swapped only the disk rather than
    # reallocating the instance. Lima's status does not surface the IP, so
    # the compare degrades to a skip there rather than a spurious failure.
    local ip_after=""
    if coop status "$INSTANCE" 2>/dev/null; then
        ip_after=$(echo "$HARNESS_OUT" | sed -n 's/.*Guest IP: \([0-9.][0-9.]*\).*/\1/p' | head -1)
    fi
    if [[ -z "$ip_before" || -z "$ip_after" ]]; then
        skip "guest IP preserved across reprovision" "status does not surface Guest IP"
    elif [[ "$ip_before" == "$ip_after" ]]; then
        pass "guest IP preserved across reprovision ($ip_after)"
    else
        fail "guest IP preserved across reprovision" "before=$ip_before after=$ip_after"
    fi

    # A `coop resize --size` must survive the wipe: the image the disk is
    # restored from may be smaller, so the reprovision may have to re-grow it.
    local disk_after=""
    if ! disk_after=$(host_disk_bytes "$INSTANCE"); then
        fail "inspect disk after reprovision" "host image size unavailable"
    elif [[ "$disk_after" -eq "$disk_before" ]]; then
        pass "disk size preserved across reprovision ($disk_after bytes)"
    else
        fail "disk size preserved across reprovision" \
            "before=$disk_before bytes after=$disk_after bytes"
    fi

    # A larger host image can still contain a shrunken guest filesystem.
    # Compare what the guest itself sees, in 1K blocks.
    local guest_fs_after=""
    guest_fs_after=$(coop_exec sh -c "df -Pk / | awk 'NR==2 {print \$2}'") || guest_fs_after=""
    if [[ -z "$guest_fs_before" || -z "$guest_fs_after" ]]; then
        skip "guest filesystem not shrunk by reprovision" "df unavailable in the guest"
    elif [[ "$guest_fs_after" -ge "$guest_fs_before" ]]; then
        pass "guest filesystem not shrunk by reprovision (${guest_fs_after} 1K-blocks)"
    else
        fail "guest filesystem not shrunk by reprovision" \
            "before=${guest_fs_before} after=${guest_fs_after} 1K-blocks (the re-grow did not reach the guest)"
    fi

    # The `coop-<name>` alias must connect again. Its Port was set to 1 above,
    # so this succeeds only if `refresh_ssh_config_if_present` rewrote the
    # block during `provision_first_boot` — the one assertion covering that
    # call, and it now discriminates on Firecracker as well as Lima. Cleaned up
    # afterwards to leave ~/.ssh/config as this phase found it.
    if [[ -n "$ssh_alias_seeded" ]]; then
        if _timeout 30 ssh "coop-$INSTANCE" echo "reprovision-alias-ok" 2>/dev/null \
            | grep -q "reprovision-alias-ok"; then
            pass "reprovision refreshes the coop-$INSTANCE ssh alias"
        else
            fail "reprovision refreshes the coop-$INSTANCE ssh alias" \
                "alias did not connect after the reprovision"
        fi
        coop ssh-config "$INSTANCE" --clean || true
    else
        skip "reprovision refreshes the coop-$INSTANCE ssh alias" \
            "alias was not installed"
    fi
}

test_destroy() {
    echo ""
    echo "=== Phase: destroy ==="

    if coop destroy "$INSTANCE"; then
        untrack_instance "$INSTANCE"
        pass "destroy exits 0"
    else
        fail "destroy exits 0" "exit code: $?"
    fi

    # Verify instance is gone from status list
    if coop status 2>/dev/null; then
        if echo "$HARNESS_OUT" | grep -q "$INSTANCE"; then
            fail "instance removed after destroy" "still listed in status"
        else
            pass "instance removed after destroy"
        fi
    else
        # No instances = status may return error or "No instances"
        pass "instance removed after destroy"
    fi
}

test_auto_resolve_no_instances() {
    echo ""
    echo "=== Phase: auto-resolve (no instances) ==="

    # After destroy, no instances should exist. Commands should fail.
    # Skip if other instances exist (pre-existing state).

    local instance_count
    instance_count=$(RUST_LOG=off "$BINARY" list --json 2>/dev/null | grep -cE '"state": "(running|stopped)"' || true)

    if [[ "$instance_count" -gt 0 ]]; then
        skip "shell rejects when no instances exist" "$instance_count instances still present"
        return
    fi

    if coop_fails shell -- echo "should-not-work"; then
        pass "shell rejects when no instances exist"
        if echo "$HARNESS_ERR" | grep -qi "no instances"; then
            pass "shell error mentions no instances"
        else
            fail "shell error mentions no instances" "stderr: $HARNESS_ERR"
        fi
    else
        fail "shell rejects when no instances exist" "should have failed"
    fi
}

# ── Idempotency tests ────────────────────────────────────────

test_idempotency() {
    echo ""
    echo "=== Phase: idempotency ==="

    # setup -y when golden image already exists should be a fast no-op
    # Must pass the same profiles as the original setup, otherwise the
    # provision script hash changes and triggers a rebuild.
    local setup_args=(setup -y)
    if [[ -n "$PROFILES" ]]; then
        setup_args+=(--profile "$PROFILES")
    fi
    if coop "${setup_args[@]}"; then
        pass "setup no-op when image exists"
    else
        fail "setup no-op when image exists" "exit code: $?"
    fi

    # destroy on already-destroyed instance should fail gracefully
    local rc=0
    "$BINARY" destroy "$INSTANCE" >/dev/null 2>&1 || rc=$?
    if [[ $rc -ne 0 ]]; then
        pass "destroy already-destroyed instance fails gracefully (exit $rc)"
    else
        pass "destroy already-destroyed instance succeeds (idempotent)"
    fi

}

# ── Project and agent workflow (--full only) ────────────────

# Setup ran earlier. Exercise `up` followed by both agent launchers, then
# confirm that `up` reuses a running project VM and restarts a stopped one.
test_project_agent_workflow() {
    echo ""
    echo "=== Phase: project and agent workflow ==="

    local agent_ws agent_name rc=0 pre_list post_list
    local binary_args=("$BINARY")
    if [[ -n "${SUITE_CONFIG:-}" ]]; then
        binary_args+=(--config "$SUITE_CONFIG")
    fi
    agent_ws=$(mktemp -d "$tmpdir/agent-ws-XXXXXX")
    agent_name=${agent_ws##*/}
    agent_name=${agent_name//[!a-zA-Z0-9_-]/-}

    ( cd "$agent_ws" && _timeout 180 "${binary_args[@]}" up \
        >"$tmpdir/agent_up_out" 2>"$tmpdir/agent_up_err" ) || rc=$?
    if [[ $rc -ne 0 ]]; then
        fail "up creates project instance" "exit: $rc; stderr: $(cat "$tmpdir/agent_up_err")"
        rm -rf "$agent_ws"
        return
    fi
    STARTED_INSTANCES+=("$agent_name")
    if "${binary_args[@]}" status "$agent_name" 2>/dev/null | grep -q -i running; then
        pass "up creates and starts project instance"
    else
        fail "up creates and starts project instance" \
            "status: $("${binary_args[@]}" status "$agent_name" 2>&1)"
        return
    fi

    # An interactive agent sees EOF without a PTY in this harness. The host
    # may still return success after an SSH failure, so require agent output.
    rc=0
    _timeout 180 "${binary_args[@]}" claude "$agent_name" -- --help \
        </dev/null >"$tmpdir/agent_claude_out" 2>"$tmpdir/agent_claude_err" || rc=$?
    if [[ $rc -eq 0 ]] && grep -q "Connecting via SSH" "$tmpdir/agent_claude_err" \
        && grep -qiE '^Usage: claude([[:space:]]|$)' "$tmpdir/agent_claude_out"; then
        pass "claude help runs in project instance"
    else
        fail "claude help runs in project instance" \
            "exit: $rc; stderr: $(cat "$tmpdir/agent_claude_err"); stdout: $(cat "$tmpdir/agent_claude_out")"
    fi

    rc=0
    _timeout 180 "${binary_args[@]}" codex "$agent_name" -- --help \
        </dev/null >"$tmpdir/agent_codex_out" 2>"$tmpdir/agent_codex_err" || rc=$?
    if [[ $rc -eq 0 ]] && grep -q "Connecting via SSH" "$tmpdir/agent_codex_err" \
        && grep -q "Usage: codex" "$tmpdir/agent_codex_out"; then
        pass "codex help runs in project instance"
    else
        fail "codex help runs in project instance" \
            "exit: $rc; stderr: $(cat "$tmpdir/agent_codex_err"); stdout: $(cat "$tmpdir/agent_codex_out")"
    fi

    pre_list=$("${binary_args[@]}" list 2>/dev/null | sort)
    if ( cd "$agent_ws" && _timeout 180 "${binary_args[@]}" up >/dev/null 2>&1 ); then
        post_list=$("${binary_args[@]}" list 2>/dev/null | sort)
        if [[ "$pre_list" == "$post_list" ]]; then
            pass "up reuses running project instance"
        else
            fail "up reuses running project instance" "instance list changed"
        fi
    else
        fail "up reuses running project instance" "repeated up failed"
    fi

    if ! coop stop "$agent_name"; then
        fail "stop project instance before restart" "exit code: $?"
        return
    fi
    if ( cd "$agent_ws" && _timeout 180 "${binary_args[@]}" up >/dev/null 2>&1 ) \
        && "${binary_args[@]}" status "$agent_name" 2>/dev/null | grep -q -i running; then
        pass "up restarts stopped project instance"
    else
        fail "up restarts stopped project instance" \
            "status: $("${binary_args[@]}" status "$agent_name" 2>&1)"
    fi

    coop destroy "$agent_name" 2>/dev/null || true
    untrack_instance "$agent_name"
    rm -rf "$agent_ws"
}

# ── Project workflow tests (`coop up`, --full only) ───────────

test_up_larger_firecracker_disk() {
    if [[ $(uname -s) != Linux ]]; then
        skip "coop up --disk guest growth" "Firecracker only"
        return
    fi

    local template="$HOME/.coop/images/default/rootfs-template.ext4"
    local image_bytes target_gib target_bytes base_fs_bytes guest_fs_bytes content
    image_bytes=$(stat -c %s "$template") || {
        fail "inspect base image for up --disk" "missing image"
        return
    }
    target_gib=$(((image_bytes + 1073741823) / 1073741824 + 1))
    target_bytes=$((target_gib * 1073741824))
    base_fs_bytes=$(sudo -n dumpe2fs -h "$template" 2>/dev/null |
        awk '/^Block count:/ { count = $3 } /^Block size:/ { size = $3 } END { if (!count || !size) exit 1; printf "%.0f", count * size }') || {
        fail "inspect ext4 size for up --disk" "dumpe2fs failed"
        return
    }

    local workspace instance
    workspace=$(mktemp -d "$tmpdir/up-growth-XXXXXX")
    instance=${workspace##*/}
    echo "growth-data" >"$workspace/keep.txt"
    STARTED_INSTANCES+=("$instance")
    if ! coop up "$workspace" --name "$instance" --disk "${target_gib}GiB" --no-agents; then
        fail "coop up --disk completes guest growth" "$HARNESS_ERR"
        return
    fi
    GUEST_INSTANCE="$instance"
    guest_fs_bytes=$(guest_exec sh -c 'df -B1 --output=size / | tail -n 1') || {
        fail "inspect up --disk ext4 size" "$(guest_stderr)"
        unset GUEST_INSTANCE
        return
    }
    content=$(guest_exec cat /workspace/keep.txt) || {
        fail "inspect up --disk workspace" "$(guest_stderr)"
        unset GUEST_INSTANCE
        return
    }
    if [[ $guest_fs_bytes -gt $base_fs_bytes ]] &&
        [[ $(host_disk_bytes "$instance") -eq $target_bytes ]] &&
        [[ $content == growth-data ]] &&
        coop status "$instance" --json &&
        [[ "$HARNESS_OUT" == *'"disk_growth_pending": false'* ]]; then
        pass "coop up --disk grows ext4 before workspace provisioning"
    else
        fail "coop up --disk grows ext4 before workspace provisioning" \
            "ext4=$guest_fs_bytes base=$base_fs_bytes status=$HARNESS_OUT"
    fi
    unset GUEST_INSTANCE
    coop stop "$instance" || fail "stop up --disk instance" "$HARNESS_ERR"
    coop destroy "$instance" || fail "destroy up --disk instance" "$HARNESS_ERR"
    untrack_instance "$instance"
}

test_up_project_workflow() {
    echo ""
    echo "=== Phase: project up ==="

    local up_ws up_inst_name
    up_ws=$(mktemp -d "$tmpdir/up-ws-XXXXXX")
    echo "up-copy-content" > "$up_ws/hello.txt"
    up_inst_name=${up_ws##*/}
    up_inst_name=${up_inst_name//[!a-zA-Z0-9_-]/-}

    if coop up "$up_ws" --no-agents; then
        STARTED_INSTANCES+=("$up_inst_name")
        pass "up copy creates project instance"
    else
        fail "up copy creates project instance" "exit code: $? stderr: $HARNESS_ERR"
        rm -rf "$up_ws"
        return
    fi

    GUEST_INSTANCE="$up_inst_name"
    local content
    if content=$(guest_exec cat /workspace/hello.txt); then
        if [[ "$content" == "up-copy-content" ]]; then
            pass "up copy syncs project into /workspace"
        else
            fail "up copy syncs project into /workspace" "got: $content"
        fi
    else
        fail "up copy syncs project into /workspace" "file not found"
    fi
    unset GUEST_INSTANCE

    local pre_list post_list
    pre_list=$("$BINARY" list 2>/dev/null | sort)
    if coop up "$up_ws"; then
        pass "up copy re-run exits 0 while running"
    else
        fail "up copy re-run exits 0 while running" "exit code: $? stderr: $HARNESS_ERR"
    fi
    post_list=$("$BINARY" list 2>/dev/null | sort)
    if [[ "$pre_list" == "$post_list" ]]; then
        pass "up copy reuses running project instance"
    else
        fail "up copy reuses running project instance" \
            "list changed (diff): $(diff <(echo "$pre_list") <(echo "$post_list"))"
    fi

    if coop stop "$up_inst_name" && coop up "$up_ws" --no-agents; then
        pass "up copy restarts stopped project instance"
    else
        fail "up copy restarts stopped project instance" "stderr: $HARNESS_ERR"
    fi

    local reject_ws data_dir
    reject_ws=$(mktemp -d "$tmpdir/up-reject-XXXXXX")
    data_dir=$(mktemp -d "$tmpdir/up-data-XXXXXX")
    if coop_fails up "$reject_ws" --extra-mount "$data_dir"; then
        if echo "$HARNESS_ERR" | grep -q "/workspace"; then
            pass "up copy rejects host-only extra mount at /workspace"
        else
            fail "up copy rejects host-only extra mount at /workspace" "stderr: $HARNESS_ERR"
        fi
    else
        fail "up copy rejects host-only extra mount at /workspace" \
            "command unexpectedly succeeded"
    fi
    rm -rf "$reject_ws" "$data_dir"

    coop destroy "$up_inst_name" 2>/dev/null || true
    untrack_instance "$up_inst_name"
    rm -rf "$up_ws"

    local mount_ws mount_inst_name
    mount_ws=$(mktemp -d "$tmpdir/up-mount-XXXXXX")
    echo "up-mount-content" > "$mount_ws/marker.txt"
    mount_inst_name=${mount_ws##*/}
    mount_inst_name=${mount_inst_name//[!a-zA-Z0-9_-]/-}

    if coop up "$mount_ws" --mount --no-agents; then
        STARTED_INSTANCES+=("$mount_inst_name")
        pass "up mount creates project instance"
    else
        fail "up mount creates project instance" "exit code: $? stderr: $HARNESS_ERR"
        rm -rf "$mount_ws"
        return
    fi

    GUEST_INSTANCE="$mount_inst_name"
    if content=$(guest_exec cat /workspace/marker.txt); then
        if [[ "$content" == "up-mount-content" ]]; then
            pass "up mount exposes project at /workspace"
        else
            fail "up mount exposes project at /workspace" "got: $content"
        fi
    else
        fail "up mount exposes project at /workspace" "file not found"
    fi

    if [[ "$(uname -s)" == "Darwin" ]]; then
        echo "live-up-update" > "$mount_ws/live.txt"
        if content=$(guest_exec cat /workspace/live.txt); then
            if [[ "$content" == "live-up-update" ]]; then
                pass "up mount is live on Lima"
            else
                fail "up mount is live on Lima" "got: $content"
            fi
        else
            fail "up mount is live on Lima" "file not found"
        fi
    else
        skip "up mount live sync" "Firecracker uses one-time rsync sync"
    fi
    unset GUEST_INSTANCE

    pre_list=$("$BINARY" list 2>/dev/null | sort)
    if coop up "$mount_ws" --mount; then
        pass "up mount re-run exits 0 while running"
    else
        fail "up mount re-run exits 0 while running" "exit code: $? stderr: $HARNESS_ERR"
    fi
    post_list=$("$BINARY" list 2>/dev/null | sort)
    if [[ "$pre_list" == "$post_list" ]]; then
        pass "up mount reuses running project instance"
    else
        fail "up mount reuses running project instance" \
            "list changed (diff): $(diff <(echo "$pre_list") <(echo "$post_list"))"
    fi

    coop destroy "$mount_inst_name" 2>/dev/null || true
    untrack_instance "$mount_inst_name"
    rm -rf "$mount_ws"
}

# Exercise both source lookup bypasses using the same assertions.
# Arguments: original instance, sibling name, ambiguity message, source args.
test_new_instance_sibling() {
    local original="$1" sibling="$2" ambiguity="$3"
    shift 3

    STARTED_INSTANCES+=("$sibling")
    if coop up "$@" --new-instance --name "$sibling" --no-agents; then
        pass "--new-instance creates sibling $sibling"
    else
        fail "--new-instance creates sibling $sibling" "$HARNESS_ERR"
        return 1
    fi

    # Distinct contents at the same guest-only path prove separate VM state.
    local original_marker sibling_marker
    if GUEST_INSTANCE="$original" guest_exec sh -c 'echo original > /tmp/coop-sibling-marker' &&
            GUEST_INSTANCE="$sibling" guest_exec sh -c 'echo sibling > /tmp/coop-sibling-marker' &&
            original_marker=$(GUEST_INSTANCE="$original" guest_exec cat /tmp/coop-sibling-marker) &&
            sibling_marker=$(GUEST_INSTANCE="$sibling" guest_exec cat /tmp/coop-sibling-marker) &&
            [[ "$original_marker" == original && "$sibling_marker" == sibling ]]; then
        pass "$original and $sibling have independent guest state"
    else
        fail "$original and $sibling have independent guest state" "$(guest_stderr)"
    fi

    if coop_fails up "$@" --new-instance --name "$sibling" --no-agents &&
            [[ "$HARNESS_ERR" == *"Instance '$sibling' already exists"* ]]; then
        pass "--new-instance rejects duplicate name $sibling"
    else
        fail "--new-instance rejects duplicate name $sibling" "$HARNESS_ERR"
    fi

    if coop_fails up "$@" --no-agents &&
            [[ "$HARNESS_ERR" == *"$ambiguity"* &&
               "$HARNESS_ERR" == *"$original"* && "$HARNESS_ERR" == *"$sibling"* ]]; then
        pass "plain up reports ambiguity between $original and $sibling"
    else
        fail "plain up reports ambiguity between $original and $sibling" "$HARNESS_ERR"
    fi
}

# ── git-repo source (--full only) ─────────────────────────────

# Exercise `coop up --git-repo`: the clone runs inside the guest, so this
# needs guest network access (already required by test_network). Uses
# octocat/Hello-World, GitHub's canonical tiny public repo, cloned
# anonymously (no [github] config). Instance-name derivation is covered
# by unit tests; here we pass --name for deterministic cleanup.
test_git_repo() {
    echo ""
    echo "=== Phase: up --git-repo (clone) ==="

    local repo_url="https://github.com/octocat/Hello-World.git"
    local gr_instance="${INSTANCE}-gitrepo"
    local data_dir
    data_dir=$(mktemp -d "$tmpdir/gitrepo-data-XXXXXX")
    echo "extra-mount-marker" > "$data_dir/marker.txt"

    # --git-repo conflicts with the local-directory sources (arg parsing,
    # no VM boot).
    local some_dir
    some_dir=$(mktemp -d "$tmpdir/gitrepo-dir-XXXXXX")
    if coop_fails up "$some_dir" --git-repo "$repo_url"; then
        pass "up --git-repo conflicts with a positional directory"
    else
        fail "up --git-repo conflicts with a positional directory" "should have failed"
    fi
    if coop_fails up --git-repo "$repo_url" --mount; then
        pass "up --git-repo conflicts with --mount"
    else
        fail "up --git-repo conflicts with --mount" "should have failed"
    fi
    rm -rf "$some_dir"

    # --extra-mount targeting /workspace collides with the clone; rejected
    if coop_fails up --git-repo "$repo_url" --name "$gr_instance" \
            --extra-mount "$data_dir:/workspace" --no-agents; then
        if echo "$HARNESS_ERR" | grep -q "/workspace"; then
            pass "up --git-repo rejects --extra-mount at /workspace"
        else
            fail "up --git-repo rejects --extra-mount at /workspace" "stderr: $HARNESS_ERR"
        fi
    else
        fail "up --git-repo rejects --extra-mount at /workspace" \
            "command unexpectedly succeeded"
    fi

    # Clone happy path plus an extra data mount in a single boot. The
    # git-repo + extra-mount combination is the workspace-sync path that
    # regressed on Firecracker before this change.
    if coop up --git-repo "$repo_url" --name "$gr_instance" \
            --extra-mount "$data_dir:/data" --no-agents \
            --post-start 'test -d /workspace/.git && cat /data/marker.txt > /tmp/clone-post-start'; then
        STARTED_INSTANCES+=("$gr_instance")
        pass "up --git-repo creates an instance"
    else
        fail "up --git-repo creates an instance" "exit code: $? stderr: $HARNESS_ERR"
        rm -rf "$data_dir"
        return
    fi

    GUEST_INSTANCE="$gr_instance"

    local hook_marker
    hook_marker=$(guest_exec cat /tmp/clone-post-start 2>/dev/null) || hook_marker=""
    if [[ "$hook_marker" == "extra-mount-marker" ]]; then
        pass "post-start runs after clone and extra mount provisioning"
    else
        fail "post-start runs after clone and extra mount provisioning" "got: $hook_marker"
    fi

    if guest_exec test -d /workspace/.git; then
        pass "up --git-repo clones the repository into /workspace"
    else
        fail "up --git-repo clones the repository into /workspace" \
            "no .git at /workspace; stderr: $(guest_stderr)"
    fi

    local head
    if head=$(guest_exec git -C /workspace rev-parse HEAD); then
        if [[ -n "$head" ]]; then
            pass "cloned repository has a valid HEAD"
        else
            fail "cloned repository has a valid HEAD" "empty rev-parse output"
        fi
    else
        fail "cloned repository has a valid HEAD" "git rev-parse failed: $(guest_stderr)"
    fi

    local marker
    if marker=$(guest_exec cat /data/marker.txt); then
        if [[ "$marker" == "extra-mount-marker" ]]; then
            pass "up --git-repo also syncs --extra-mount data"
        else
            fail "up --git-repo also syncs --extra-mount data" "got: $marker"
        fi
    else
        fail "up --git-repo also syncs --extra-mount data" "file not found at /data"
    fi

    unset GUEST_INSTANCE

    # Re-running while the instance is up reuses it: exit 0, no new instance.
    local pre_list post_list
    pre_list=$("$BINARY" list 2>/dev/null | sort)
    if coop up --git-repo "$repo_url" --name "$gr_instance"; then
        pass "up --git-repo re-run exits 0 while running"
    else
        fail "up --git-repo re-run exits 0 while running" "exit code: $? stderr: $HARNESS_ERR"
    fi
    post_list=$("$BINARY" list 2>/dev/null | sort)
    if [[ "$pre_list" == "$post_list" ]]; then
        pass "up --git-repo reuses the running instance"
    else
        fail "up --git-repo reuses the running instance" \
            "list changed: $(diff <(echo "$pre_list") <(echo "$post_list"))"
    fi

    local gr_sibling="${INSTANCE}-git-sibling"
    test_new_instance_sibling "$gr_instance" "$gr_sibling" \
        "Multiple instances share git repo" --git-repo "$repo_url" || true
    if coop destroy "$gr_sibling"; then
        untrack_instance "$gr_sibling"
    fi

    # `restore --reprovision` against a GIT-REPO-source instance, so the
    # GitRepo arm of `reprovision_workspace_inputs` has end-to-end coverage
    # too — the main reprovision phase only exercises the copy transport. The
    # instance is running here, and --reprovision stops it itself.
    # `--no-agents` for the same reason as the mount phase: the subject here is
    # the re-clone, not the bootstrap.
    GUEST_INSTANCE="$gr_instance"

    if guest_exec sh -c 'echo pre-reprovision > ~/gr-sentinel'; then
        pass "seed guest sentinel before git-repo reprovision"
    else
        fail "seed guest sentinel before git-repo reprovision" "stderr: $(guest_stderr)"
    fi

    if coop restore "$gr_instance" --reprovision -y --no-agents; then
        pass "restore --reprovision exits 0 for a git-repo instance"

        local gr_sentinel gr_head_after
        if ! gr_sentinel=$(guest_exec sh -c 'test -e ~/gr-sentinel && echo present || echo absent'); then
            fail "git-repo reprovision wipes guest filesystem state" \
                "guest unreachable after reprovision; stderr: $(guest_stderr)"
        elif [[ "$gr_sentinel" == "absent" ]]; then
            pass "git-repo reprovision wipes guest filesystem state"
        else
            fail "git-repo reprovision wipes guest filesystem state" \
                "~/gr-sentinel is '$gr_sentinel' (expected 'absent')"
        fi

        # The clone was re-run from the URL in workspace.json: /workspace was
        # wiped with the disk, so a valid HEAD can only come from a re-clone.
        if gr_head_after=$(guest_exec git -C /workspace rev-parse HEAD); then
            if [[ -n "$gr_head_after" ]]; then
                pass "git-repo reprovision re-clones the repository"
            else
                fail "git-repo reprovision re-clones the repository" \
                    "empty rev-parse output"
            fi
        else
            fail "git-repo reprovision re-clones the repository" \
                "git rev-parse failed: $(guest_stderr)"
        fi

        # Deliberately no assertion on /data. `--extra-mount` is not replayed
        # by coop, but whether the mount point itself survives is backend
        # dependent (Firecracker syncs once at create; Lima's own mount
        # declaration may re-establish it on a fresh boot), and asserting
        # either way would be wrong on one of them.
    else
        fail "restore --reprovision exits 0 for a git-repo instance" \
            "exit code: $?; stderr: $HARNESS_ERR"
    fi

    unset GUEST_INSTANCE

    coop destroy "$gr_instance" 2>/dev/null || true
    untrack_instance "$gr_instance"
    rm -rf "$data_dir"
}

# ── Workspace sync tests (--full only) ────────────────────────

test_workspace_sync() {
    echo ""
    echo "=== Phase: workspace sync ==="

    local ws_instance="${INSTANCE}-ws"

    # Create a temp workspace directory with test files
    ws_tmpdir=$(mktemp -d)
    echo "workspace-test-content" > "$ws_tmpdir/hello.txt"
    touch "$ws_tmpdir/subdir_marker"
    mkdir -p "$ws_tmpdir/subdir"
    echo "nested" > "$ws_tmpdir/subdir/nested.txt"

    local excluded
    mkdir -p "$ws_tmpdir/files" "$ws_tmpdir/links"
    for excluded in node_modules target __pycache__ .venv .coop; do
        mkdir -p "$ws_tmpdir/$excluded" "$ws_tmpdir/subdir/$excluded"
        echo excluded > "$ws_tmpdir/$excluded/marker"
        echo excluded > "$ws_tmpdir/subdir/$excluded/marker"
        echo retained > "$ws_tmpdir/files/$excluded"
        ln -s ../subdir "$ws_tmpdir/links/$excluded"
    done

    # Initialise a git repo so the .git/ inclusion path (issue #91) is
    # exercised end-to-end. Use a local-only commit; no remote is set up.
    (
        cd "$ws_tmpdir" && \
        git init --quiet --initial-branch=main && \
        git -c user.email=ci@test -c user.name=CI commit --allow-empty --quiet -m "init"
    ) || fail "set up git repo in workspace tmpdir" "git init/commit failed"

    # Create instance for the workspace.
    local args=(up "$ws_tmpdir" --name "$ws_instance" --no-agents)
    if coop "${args[@]}"; then
        STARTED_INSTANCES+=("$ws_instance")
        pass "up with workspace exits 0"
    else
        fail "up with workspace exits 0" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        return
    fi

    # Verify files were synced to guest
    local file_content
    GUEST_INSTANCE="$ws_instance"

    if guest_exec sh -c 'for name in node_modules target __pycache__ .venv .coop; do
        test ! -e "/workspace/$name" && test ! -e "/workspace/subdir/$name" &&
        test -f "/workspace/files/$name" && test -L "/workspace/links/$name" || exit 1
    done'; then
        pass "initial copy applies directory-only rsync exclusions"
    else
        fail "initial copy applies directory-only rsync exclusions" "stderr: $(guest_stderr)"
    fi

    if file_content=$(guest_exec cat /workspace/hello.txt); then
        if [[ "$file_content" == "workspace-test-content" ]]; then
            pass "workspace file synced to guest"
        else
            fail "workspace file synced to guest" "got: $file_content"
        fi
    else
        fail "workspace file synced to guest" "file not found in guest"
    fi

    # Verify nested directory was synced
    if file_content=$(guest_exec cat /workspace/subdir/nested.txt); then
        if echo "$file_content" | grep -q "nested"; then
            pass "nested workspace files synced"
        else
            fail "nested workspace files synced" "got: $file_content"
        fi
    else
        fail "nested workspace files synced" "nested file not found"
    fi

    # Issue #91: `.git/` is now included by default. Verify the guest has
    # a usable git workspace, not just the HEAD file.
    if guest_exec test -f /workspace/.git/HEAD; then
        pass ".git/ directory transferred to guest"
    else
        fail ".git/ directory transferred to guest" "/workspace/.git/HEAD missing"
    fi

    if guest_exec git -C /workspace rev-parse HEAD >/dev/null; then
        pass "guest git repo is functional after sync"
    else
        fail "guest git repo is functional after sync" \
            "git rev-parse HEAD failed: $(guest_stderr)"
    fi

    # Modify a worktree file and both spellings of Git administration data in
    # the guest. Pull must retrieve only the worktree change. The mixed-case
    # alias matters on case-insensitive macOS filesystems, where it resolves to
    # the same destination entry as `.git`.
    coop_exec sh -c \
        'echo modified-in-guest > /workspace/hello.txt && git -C /workspace config core.fsmonitor ./guest-payload && mkdir -p /workspace/.GIT && echo guest-alias > /workspace/.GIT/config' || true

    guest_exec sh -c 'for name in node_modules target __pycache__ .venv .coop; do
        mkdir -p "/workspace/$name" "/workspace/subdir/$name" || exit 1
        echo excluded > "/workspace/$name/marker" || exit 1
    done' || fail "seed guest build directories" "stderr: $(guest_stderr)"

    local pull_dir
    pull_dir=$(mktemp -d)
    if coop pull "$ws_instance" --dir "$pull_dir"; then
        pass "pull into empty destination exits 0 without --force"

        for excluded in node_modules target __pycache__ .venv .coop; do
            if [[ ! -e "$pull_dir/$excluded" && ! -e "$pull_dir/subdir/$excluded" &&
                  -f "$pull_dir/files/$excluded" && -L "$pull_dir/links/$excluded" ]]; then
                pass "pull applies directory-only exclusion: $excluded"
            else
                fail "pull applies directory-only exclusion: $excluded" "unexpected copied entries"
            fi
        done

        local pulled
        pulled=$(cat "$pull_dir/hello.txt" 2>/dev/null)
        if echo "$pulled" | grep -q "modified-in-guest"; then
            pass "pull retrieves guest changes"
        else
            fail "pull retrieves guest changes" "got: $pulled"
        fi
        if [[ ! -e "$pull_dir/.git" && ! -e "$pull_dir/.GIT" ]]; then
            pass "pull best-effort filter omits common guest Git paths"
        else
            fail "pull best-effort filter omits common guest Git paths" \
                "guest .git or case alias reached the host"
        fi
        if echo "$HARNESS_ERR" | grep -q "potentially malicious"; then
            pass "pull warns that guest-controlled files may be malicious"
        else
            fail "pull warns that guest-controlled files may be malicious" \
                "stderr: $HARNESS_ERR"
        fi
    else
        fail "pull exits 0" "exit code: $?"
    fi
    rm -rf "$pull_dir"

    # A destination populated by an affected older release may contain active
    # Git configuration. Pull must reject a nonempty destination without
    # invoking host Git. The clean-filter fixture models a legacy destination,
    # while the PATH probe records any host Git invocation directly.
    local legacy_root legacy_repo legacy_marker legacy_git_probe legacy_git_bin
    legacy_root=$(mktemp -d)
    legacy_repo="$legacy_root/repo"
    legacy_marker="$legacy_root/HOST_GIT_EXECUTED"
    legacy_git_probe="$legacy_root/HOST_GIT_INVOKED"
    legacy_git_bin="$legacy_root/bin"
    git init -q "$legacy_repo"
    git -C "$legacy_repo" config user.name "coop integration"
    git -C "$legacy_repo" config user.email "coop@example.invalid"
    printf 'original\n' > "$legacy_repo/tracked"
    printf 'tracked filter=coop-host-marker\n' > "$legacy_repo/.gitattributes"
    git -C "$legacy_repo" add tracked .gitattributes
    git -C "$legacy_repo" commit -qm baseline
    git -C "$legacy_repo" config filter.coop-host-marker.clean \
        "sh -c 'touch \"$legacy_marker\"; cat'"
    printf 'changed!\n' > "$legacy_repo/tracked"
    mkdir "$legacy_git_bin"
    cat > "$legacy_git_bin/git" <<EOF
#!/bin/sh
touch "$legacy_git_probe"
exit 99
EOF
    chmod +x "$legacy_git_bin/git"

    if PATH="$legacy_git_bin:$PATH" coop pull "$ws_instance" --dir "$legacy_repo"; then
        fail "pull refuses nonempty destination without --force" \
            "pull unexpectedly succeeded"
    elif echo "$HARNESS_ERR" | grep -q "non-empty destination" &&
            echo "$HARNESS_ERR" | grep -q -- "--force"; then
        pass "pull refuses nonempty destination without --force"
    else
        fail "pull refusal explains --force" "stderr: $HARNESS_ERR"
    fi
    if [[ ! -e "$legacy_marker" && ! -e "$legacy_git_probe" ]]; then
        pass "pull refusal does not invoke host Git on legacy destination"
    else
        fail "pull refusal does not invoke host Git on legacy destination" \
            "host Git was invoked or the guest-authored clean filter executed"
    fi

    if PATH="$legacy_git_bin:$PATH" coop pull "$ws_instance" --force --dir "$legacy_repo"; then
        pass "pull --force authorizes nonempty destination"
    else
        fail "pull --force authorizes nonempty destination" \
            "exit code: $?; stderr: $HARNESS_ERR"
    fi
    if [[ ! -e "$legacy_marker" && ! -e "$legacy_git_probe" ]]; then
        pass "pull --force does not invoke host Git"
    else
        fail "pull --force does not invoke host Git" \
            "host Git was invoked or the guest-authored clean filter executed"
    fi
    rm -rf "$legacy_root"

    local host_git_before host_git_after
    host_git_before=$(cksum "$ws_tmpdir/.git/config")
    if coop pull "$ws_instance" --force --dir "$ws_tmpdir"; then
        host_git_after=$(cksum "$ws_tmpdir/.git/config")
        if [[ "$host_git_after" == "$host_git_before" ]] &&
                ! grep -q core.fsmonitor "$ws_tmpdir/.git/config"; then
            pass "pull best-effort filter leaves common host Git path untouched"
        else
            fail "pull best-effort filter leaves common host Git path untouched" \
                "host .git config changed"
        fi
    else
        fail "pull into existing host repository exits 0" "exit code: $?"
    fi

    # Push: modify locally, push to guest, verify
    echo "pushed-from-host" > "$ws_tmpdir/hello.txt"
    if coop push "$ws_instance" --force --dir "$ws_tmpdir"; then
        pass "push exits 0"

        local pushed_content
        pushed_content=$(guest_exec cat /workspace/hello.txt)
        if echo "$pushed_content" | grep -q "pushed-from-host"; then
            pass "push delivers host changes to guest"
        else
            fail "push delivers host changes to guest" "got: $pushed_content"
        fi
    else
        fail "push exits 0" "exit code: $?"
    fi

    unset GUEST_INSTANCE

    # Clean up workspace instance
    coop destroy "$ws_instance" 2>/dev/null || true
    untrack_instance "$ws_instance"

    rm -rf "$ws_tmpdir"
    ws_tmpdir=""
}

# Copy/pull must not synthesize AppleDouble sidecars from macOS metadata.
# Exercise xattr-bearing source files against the Linux guest.
test_appledouble_sidecars() {
    echo ""
    echo "=== Phase: appledouble sidecars (macOS --copy round-trip) ==="

    if [[ "$(uname -s)" != "Darwin" ]]; then
        skip "copy/pull round-trip creates no AppleDouble sidecars" "macOS-only"
        return
    fi

    local ad_instance="${INSTANCE}-appledouble"
    local repo_dir="$tmpdir/appledouble-repo"
    local pull_dir="$tmpdir/appledouble-pull"

    mkdir -p "$repo_dir"
    (
        cd "$repo_dir" && \
        git init --quiet --initial-branch=main && \
        echo "hi" > AGENTS.md && \
        git add . && \
        git -c user.email=ci@test -c user.name=CI commit --quiet -m "init" && \
        xattr -w com.example.coop-test value AGENTS.md
    ) || {
        fail "set up xattr-bearing git repo" "git init/commit/xattr failed"
        return
    }

    local sidecars
    sidecars=$(find "$repo_dir" -name '._*')
    if [[ -n "$sidecars" ]]; then
        fail "source fixture is sidecar-free" "found: $sidecars"
        return
    fi

    if coop up "$repo_dir" --name "$ad_instance" --copy \
        --no-agents --no-prompt; then
        STARTED_INSTANCES+=("$ad_instance")
        pass "up --copy with xattr-bearing repo exits 0"
    else
        fail "up --copy with xattr-bearing repo exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    GUEST_INSTANCE="$ad_instance"
    if sidecars=$(coop_exec sh -c 'find /workspace -name "._*"'); then
        if [[ -z "$sidecars" ]]; then
            pass "guest workspace has no AppleDouble sidecars"
        else
            fail "guest workspace has no AppleDouble sidecars" "found: $sidecars"
        fi
    else
        fail "guest workspace has no AppleDouble sidecars" \
            "find failed: $(guest_stderr)"
    fi
    unset GUEST_INSTANCE

    mkdir -p "$pull_dir"
    if coop pull "$ad_instance" --force --dir "$pull_dir"; then
        sidecars=$(find "$pull_dir" -name '._*')
        if [[ -z "$sidecars" ]]; then
            pass "pulled checkout has no AppleDouble sidecars"
        else
            fail "pulled checkout has no AppleDouble sidecars" "found: $sidecars"
        fi
    else
        fail "pull for sidecar check exits 0" "stderr: $HARNESS_ERR"
    fi

    coop destroy "$ad_instance" 2>/dev/null || true
    untrack_instance "$ad_instance"
}

# ── Multi-instance tests (--full only) ────────────────────────

# Read one guest's IPv4 address. The interface is eth0 on this backend —
# src/setup.rs writes `[Match] Name=eth0` and src/vm.rs sets iface_id "eth0".
guest_ip_of() {
    local addresses
    GUEST_INSTANCE="$1"
    if ! addresses=$(guest_exec ip -4 -o addr show dev eth0); then
        echo "Cannot read guest IPv4 addresses: $(guest_stderr)" >&2
        return 1
    fi
    # The kernel and systemd can install the same IP with different prefixes.
    # Deduplicate addresses, not entire CIDRs; never concatenate separate IPs.
    printf '%s\n' "$addresses" | awk '
        NF {
            split($4, cidr, "/")
            n = split(cidr[1], octet, ".")
            if ($3 != "inet" || n != 4) invalid = 1
            for (i = 1; i <= n; i++)
                if (octet[i] !~ /^[0-9]+$/ || octet[i] + 0 > 255) invalid = 1
            if (!seen[cidr[1]]++) { count++; address = cidr[1] }
        }
        END {
            if (invalid || count != 1) {
                print "Expected one distinct valid guest IPv4 address; found " count > "/dev/stderr"
                exit 1
            }
            print address
        }
    '
}

# The stdout token distinguishes a validated no-reply result from sudo or SSH
# failure; keep ping diagnostics on stderr. Only the host helper uses 42 for no
# reply, so infrastructure failures cannot manufacture a pass.
guest_ping() {
    local result
    # shellcheck disable=SC2016 # Expanded by the guest shell, not the host.
    if ! result=$(guest_exec sudo -n sh -c '
        ping -n -c 1 -W 2 -w 3 "$1" >&2
        rc=$?
        case "$rc" in
            0) printf "reachable\n" ;;
            1) printf "no-reply\n" ;;
            *) exit 1 ;;
        esac
    ' sh "$1"); then
        return 43
    fi
    case "$result" in
        reachable) return 0 ;;
        no-reply) return 42 ;;
        *) echo "Unexpected ping result: $result" >&2; return 43 ;;
    esac
}

assert_guest_ping_blocked() {
    local address="$1" label="$2" output rc
    if output=$(guest_ping "$address"); then
        fail "$label" "ping $address succeeded"
    else
        rc=$?
        if [[ "$rc" == 42 ]]; then
            pass "$label"
        else
            fail "$label" "ping probe failed (exit $rc): $output; stderr: $(guest_stderr)"
        fi
    fi
}

# Install <dest>/32 via the gateway and confirm it took — a route that silently
# failed to install would make the probe fall back to the on-link path that L2
# isolation already blocks.
guest_route_via() {
    GUEST_INSTANCE="$1"
    guest_exec sudo ip route replace "$2/32" via "$3" >/dev/null 2>&1 || return 1
    guest_exec ip route get "$2" 2>/dev/null | grep -q "via $3"
}

# Two live instances must not reach each other by either path, without losing
# guest->host. Firecracker-only; each Lima VM has its own user-mode NAT.
# An unisolated guest boots and works exactly like an isolated one, so without
# this a regression in either control is invisible.
assert_guest_isolation() {
    local inst_a="$1" inst_b="$2" ip_a ip_b gateway ip tap output rc rules

    if [[ "$(uname -s)" == "Darwin" ]]; then
        skip "guest-to-guest isolation" "Firecracker-only (Lima VMs use per-VM NAT)"
        return
    fi

    if ! ip_a=$(guest_ip_of "$inst_a") || ! ip_b=$(guest_ip_of "$inst_b"); then
        fail "guest-to-guest isolation" "cannot determine distinct guest IPv4 addresses"
        return
    fi
    GUEST_INSTANCE="$inst_a"
    gateway=$(guest_exec sh -c "ip -4 route show default | awk '{print \$3}' | head -1" \
        2>/dev/null | tr -d '[:space:]')
    if [[ -z "$ip_a" || -z "$ip_b" || "$ip_a" == "$ip_b" || -z "$gateway" ]]; then
        unset GUEST_INSTANCE
        fail "guest-to-guest isolation" "bad addressing: a='$ip_a' b='$ip_b' gw='$gateway'"
        return
    fi

    # Instance::guest_ip uses 172.16.0.(index + 2), and tap_device uses tap<index>.
    # Read each flag directly: br_netfilter can make the FORWARD DROP mask a
    # missing L2 control in the direct-ping assertion below.
    for ip in "$ip_a" "$ip_b"; do
        if [[ ! "$ip" =~ ^172\.16\.0\.([0-9]{1,3})$ ]]; then
            fail "guest address identifies a TAP" "unexpected guest IPv4 address: $ip"
            unset GUEST_INSTANCE
            return
        fi
        if (( 10#${BASH_REMATCH[1]} < 2 || 10#${BASH_REMATCH[1]} > 254 )); then
            fail "guest address identifies a TAP" "guest address outside instance range: $ip"
            unset GUEST_INSTANCE
            return
        fi
        tap="tap$(( 10#${BASH_REMATCH[1]} - 2 ))"
        if sudo -n bridge -d link show dev "$tap" 2>/dev/null | grep -q 'isolated on'; then
            pass "$tap is an isolated bridge port"
        else
            fail "$tap is an isolated bridge port" "isolated on flag is absent"
        fi
    done

    # A working gateway probe is the positive control for blocked-peer probes.
    if output=$(guest_ping "$gateway"); then
        pass "guest A still reaches the host gateway"
    else
        rc=$?
        fail "guest A still reaches the host gateway" \
            "ping probe exit $rc: $output; stderr: $(guest_stderr)"
        unset GUEST_INSTANCE
        return
    fi

    # br_netfilter may also block this path; the TAP flags are checked above.
    assert_guest_ping_blocked "$ip_b" "guest A cannot ping guest B directly"

    # L3: routed path, blocked by the FORWARD DROP. Both guests need the /32 —
    # with only A's route, B answers over its connected /24 (two isolated
    # ports), so the reply dies at L2 and the ping fails whether or not the
    # rule exists. Attributable only under an ACCEPT policy; a DROP policy
    # (any host that has run dockerd) would fail the ping either way.
    if ! rules=$(sudo -n iptables -S FORWARD 2>"$tmpdir/firewall_stderr"); then
        fail "guest A cannot reach guest B via the host gateway" \
            "cannot inspect host FORWARD policy: $(cat "$tmpdir/firewall_stderr")"
        unset GUEST_INSTANCE
        return
    fi
    if ! printf '%s\n' "$rules" | grep -q '^-P FORWARD ACCEPT'; then
        skip "guest A cannot reach guest B via the host gateway" \
            "host FORWARD policy is not ACCEPT"
    elif guest_route_via "$inst_a" "$ip_b" "$gateway" &&
        guest_route_via "$inst_b" "$ip_a" "$gateway"; then
        GUEST_INSTANCE="$inst_a"
        assert_guest_ping_blocked "$ip_b" "guest A cannot reach guest B via the host gateway"
    else
        fail "guest A cannot reach guest B via the host gateway" \
            "could not install the /32 routes the probe depends on"
    fi
    # The first route may have been installed even when the second failed.
    if printf '%s\n' "$rules" | grep -q '^-P FORWARD ACCEPT'; then
        GUEST_INSTANCE="$inst_a"
        guest_exec sudo -n ip route del "$ip_b/32" >/dev/null 2>&1 || true
        GUEST_INSTANCE="$inst_b"
        guest_exec sudo -n ip route del "$ip_a/32" >/dev/null 2>&1 || true
    fi

    unset GUEST_INSTANCE
}

test_multi_instance() {
    echo ""
    echo "=== Phase: multi-instance ==="

    local inst_a="${INSTANCE}-a"
    local inst_b="${INSTANCE}-b"
    local ws_a="$tmpdir/${inst_a}-ws"
    mkdir -p "$ws_a"

    # Create two instances from the same project directory.
    if coop up "$ws_a" --name "$inst_a" --no-agents; then
        STARTED_INSTANCES+=("$inst_a")
        pass "up creates instance A ($inst_a)"
    else
        fail "up creates instance A ($inst_a)" "exit code: $?"
        return
    fi

    test_new_instance_sibling "$inst_a" "$inst_b" \
        "Multiple instances share workspace" "$ws_a" || return

    # Status should list both
    if coop status; then
        local listed_a=false listed_b=false
        if echo "$HARNESS_OUT" | grep -q "$inst_a"; then listed_a=true; fi
        if echo "$HARNESS_OUT" | grep -q "$inst_b"; then listed_b=true; fi

        if $listed_a && $listed_b; then
            pass "status lists both instances"
        else
            fail "status lists both instances" "a=$listed_a b=$listed_b output=$HARNESS_OUT"
        fi
    else
        fail "status lists both instances" "status failed"
    fi

    # Auto-resolve should fail when multiple instances are running
    if coop_fails shell -- echo "should-not-work"; then
        pass "shell rejects auto-resolve with multiple running"
        if echo "$HARNESS_ERR" | grep -qi "multiple"; then
            pass "error mentions multiple running instances"
        else
            fail "error mentions multiple running instances" "stderr: $HARNESS_ERR"
        fi
    else
        fail "shell rejects auto-resolve with multiple running" "should have failed"
    fi

    # Explicit name should still work with multiple instances
    if RUST_LOG=off "$BINARY" shell "$inst_a" -- echo "explicit-ok" 2>/dev/null | grep -q "explicit-ok"; then
        pass "shell with explicit name works among multiple"
    else
        fail "shell with explicit name works among multiple"
    fi

    # Both should be independently accessible via SSH
    GUEST_INSTANCE="$inst_a"
    local hostname_a hostname_b
    hostname_a=$(guest_exec hostname) || hostname_a=""
    GUEST_INSTANCE="$inst_b"
    hostname_b=$(guest_exec hostname) || hostname_b=""
    unset GUEST_INSTANCE

    if [[ -n "$hostname_a" && -n "$hostname_b" ]]; then
        pass "both instances reachable via SSH"
        if [[ "$hostname_a" != "$hostname_b" ]]; then
            pass "instances have distinct hostnames ($hostname_a vs $hostname_b)"
        else
            # Same hostname is okay if using generic image
            skip "instances have distinct hostnames" "both report: $hostname_a"
        fi
    else
        fail "both instances reachable via SSH" "a='$hostname_a' b='$hostname_b'"
    fi

    assert_guest_isolation "$inst_a" "$inst_b"

    # Clean up
    coop destroy "$inst_a" 2>/dev/null || true
    coop destroy "$inst_b" 2>/dev/null || true
    untrack_instance "$inst_a"
    untrack_instance "$inst_b"
}

# ── Custom profiles test (--full only) ───────────────────────

test_custom_profiles() {
    echo ""
    echo "=== Phase: custom profiles ==="

    # Create a config with a custom profile
    local cfg_dir
    cfg_dir=$(mktemp -d)
    local cfg_file="$cfg_dir/config.toml"
    cat > "$cfg_file" <<'CFGEOF'
[profiles.test-custom]
apt_packages = ["cowsay"]
post_install = '''
echo 'custom-profile-marker' > /etc/custom-profile-installed
printf '#!/bin/sh\necho codex-cli 9.9.9-profile\n' > /usr/local/bin/codex
chmod 0755 /usr/local/bin/codex
printf '#!/bin/sh\nexit 0\n' > /usr/local/bin/codex-code-mode-host
chmod 0755 /usr/local/bin/codex-code-mode-host
'''
CFGEOF

    # Build an image with the custom profile
    local custom_img="custom-test-$$"
    if "$BINARY" --config "$cfg_file" setup -y --image "$custom_img" --profile test-custom 2>"$tmpdir/stderr"; then
        pass "setup --image with custom profile exits 0"
    else
        local err
        err=$(cat "$tmpdir/stderr")
        fail "setup with custom profile exits 0" "exit code: $? stderr: $err"
        rm -rf "$cfg_dir"
        return
    fi

    if coop images && [[ "$HARNESS_OUT" == *default* && "$HARNESS_OUT" == *"$custom_img"* ]]; then
        pass "images lists default and custom named image"
    else
        fail "images lists default and custom named image" "output: $HARNESS_OUT"
    fi

    # Create instance from custom image
    local inst_name="${INSTANCE}-custom"
    local custom_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$custom_ws"
    if "$BINARY" --config "$cfg_file" up "$custom_ws" --name "$inst_name" --no-agents --image "$custom_img" 2>"$tmpdir/stderr"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up with custom profile image exits 0"
    else
        fail "up with custom profile image exits 0" "exit code: $?"
        rm -rf "$cfg_dir"
        return
    fi

    if coop status && [[ "$HARNESS_OUT" == *"$custom_img"* ]]; then
        pass "status shows custom named image"
    else
        fail "status shows custom named image" "output: $HARNESS_OUT"
    fi

    # Verify custom profile effects in guest
    GUEST_INSTANCE="$inst_name"
    local marker
    marker=$(guest_exec cat /etc/custom-profile-installed) || marker=""
    if [[ "$(guest_exec /usr/local/bin/codex --version)" == "codex-cli 9.9.9-profile" ]]; then
        pass "custom profile's complete Codex pair is not replaced by the native installer"
    else
        fail "custom profile's complete Codex pair is not replaced by the native installer" \
            "stderr: $(guest_stderr)"
    fi

    # This image skipped the native installer, so it exercises migration from
    # a system command without depending on the native package's cache layout.
    # shellcheck disable=SC2016 # Inspect the guest user's launcher.
    if guest_exec sh -c 'test ! -e "$HOME/.local/bin/codex"'; then
        pass "custom image has no native Codex launcher before migration"
    else
        fail "custom image has no native Codex launcher before migration" \
            "stderr: $(guest_stderr)"
    fi
    if seed_codex_update_config; then
        if coop agent update "$inst_name" --agent codex; then
            pass "agent update migrates the profile's system Codex installation"
        else
            fail "agent update migrates the profile's system Codex installation" \
                "stderr: $HARNESS_ERR"
        fi
        check_native_codex
        check_codex_config_preserved "migration"
    else
        fail "prepare Codex config before migration" "stderr: $(guest_stderr)"
    fi
    unset GUEST_INSTANCE

    if echo "$marker" | grep -q "custom-profile-marker"; then
        pass "custom profile post_install script ran"
    else
        fail "custom profile post_install script ran" "marker: '$marker'"
    fi

    # Clean up
    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    if coop images --delete "$custom_img"; then
        pass "images --delete custom named image exits 0"
    else
        fail "images --delete custom named image exits 0" "exit code: $?"
    fi
    if coop images && [[ "$HARNESS_OUT" != *"$custom_img"* ]]; then
        pass "custom named image is absent after deletion"
    else
        fail "custom named image is absent after deletion" "output: $HARNESS_OUT"
    fi
    rm -rf "$cfg_dir"
}

# ── Built-in profiles test (--full only) ──────────────────────

test_builtin_profiles() {
    echo ""
    echo "=== Phase: built-in profiles ==="

    # Build-on-demand via up. The sorted profile list derives the
    # node-python image name. These cover apt-only (python) and
    # pre-install script (node/NodeSource).
    local img_name="node-python"
    coop images --delete "$img_name" 2>/dev/null || true

    local inst_name="${INSTANCE}-prof"
    local prof_ws
    prof_ws=$(mktemp -d)
    echo "profile workspace" > "$prof_ws/README.md"
    if coop up "$prof_ws" --name "$inst_name" --profile python,node --no-agents; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up --profile python,node exits 0"
    else
        fail "up --profile python,node exits 0" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        rm -rf "$prof_ws"
        return
    fi

    if coop images; then
        if echo "$HARNESS_OUT" | grep -q "^${img_name} "; then
            pass "derived profile image is listed"
        else
            fail "derived profile image is listed" "output: $HARNESS_OUT"
        fi
    else
        fail "images exits 0 after up --profile" "exit code: $?"
    fi

    GUEST_INSTANCE="$inst_name"

    # Verify python profile
    local py_ver
    if py_ver=$(guest_exec python3 --version); then
        pass "python3 installed ($py_ver)"
    else
        fail "python3 installed (profile: python)"
    fi

    if guest_exec python3 -c 'import venv' >/dev/null; then
        pass "python3-venv available"
    else
        fail "python3-venv available"
    fi

    # Verify node profile
    local node_ver
    if node_ver=$(guest_exec node --version); then
        pass "node installed ($node_ver)"
    else
        fail "node installed (profile: node)"
    fi

    if guest_exec npm --version >/dev/null; then
        pass "npm installed"
    else
        fail "npm installed"
    fi

    unset GUEST_INSTANCE

    # Clean up
    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    coop images --delete "$img_name" 2>/dev/null || true
    rm -rf "$prof_ws"
}

test_builtin_profile_plugins() {
    echo ""
    echo "=== Phase: built-in profile plugins ==="

    if [[ "$(uname -s)" != "Darwin" ]]; then
        skip "built-in profile plugins" \
            "Firecracker does not yet install profile-provided Claude plugins"
        return
    fi

    local img_name="c-rust-plugins-$$"
    coop images --delete "$img_name" 2>/dev/null || true

    if coop setup -y --image "$img_name" --profile c,rust; then
        pass "setup fresh c,rust profile image exits 0"
    else
        fail "setup fresh c,rust profile image exits 0" "stderr: $HARNESS_ERR"
        return
    fi

    local inst_name="${INSTANCE}-profile-plugins"
    local prof_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$prof_ws"
    if coop up "$prof_ws" --name "$inst_name" --image "$img_name"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up with c,rust profile image exits 0"
    else
        fail "up with c,rust profile image exits 0" "stderr: $HARNESS_ERR"
        coop images --delete "$img_name" 2>/dev/null || true
        return
    fi

    GUEST_INSTANCE="$inst_name"

    local marketplaces
    if marketplaces=$(guest_exec /home/ubuntu/.local/bin/claude plugin marketplace list --json) \
        && python3 -c 'import json, sys; assert any(m.get("name") == "claude-plugins-official" for m in json.load(sys.stdin))' \
            <<< "$marketplaces"; then
        pass "official Claude plugin marketplace registered"
    else
        fail "official Claude plugin marketplace registered" \
            "state: ${marketplaces:-<unavailable>} stderr: $(guest_stderr)"
    fi

    local plugins
    if plugins=$(guest_exec /home/ubuntu/.local/bin/claude plugin list --json) \
        && python3 -c 'import json, sys; ids = {p.get("id") for p in json.load(sys.stdin)}; assert {"clangd-lsp@claude-plugins-official", "rust-analyzer-lsp@claude-plugins-official"} <= ids' \
            <<< "$plugins"; then
        pass "built-in profile Claude plugins installed"
    else
        fail "built-in profile Claude plugins installed" \
            "state: ${plugins:-<unavailable>} stderr: $(guest_stderr)"
    fi

    unset GUEST_INSTANCE
    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    coop images --delete "$img_name" 2>/dev/null || true
}

# ── Host mount tests (--full only) ────────────────────────────
#
# Lima: virtiofs (live bidirectional sync)
# Firecracker: rsync one-time sync (push/pull for ongoing)

test_host_mount() {
    echo ""
    echo "=== Phase: host mount ==="

    local mount_instance="${INSTANCE}-mnt"
    local mount_dir
    mount_dir=$(mktemp -d)
    echo "mount-test-content" > "$mount_dir/sentinel.txt"
    mkdir -p "$mount_dir/subdir"
    echo "nested-mount" > "$mount_dir/subdir/deep.txt"

    # Create instance with project mount at /workspace
    if coop up "$mount_dir" --name "$mount_instance" --no-agents --mount; then
        STARTED_INSTANCES+=("$mount_instance")
        pass "up --mount exits 0"
    else
        fail "up --mount exits 0" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        rm -rf "$mount_dir"
        return
    fi

    GUEST_INSTANCE="$mount_instance"

    # Verify host files are visible in guest at /workspace
    local content
    if content=$(guest_exec cat /workspace/sentinel.txt); then
        if [[ "$content" == "mount-test-content" ]]; then
            pass "mounted file readable in guest"
        else
            fail "mounted file readable in guest" "got: $content"
        fi
    else
        fail "mounted file readable in guest" "file not found"
    fi

    # Verify nested directory
    if content=$(guest_exec cat /workspace/subdir/deep.txt); then
        if echo "$content" | grep -q "nested-mount"; then
            pass "nested mounted file readable"
        else
            fail "nested mounted file readable" "got: $content"
        fi
    else
        fail "nested mounted file readable" "file not found"
    fi

    # Live sync tests: only on Lima (virtiofs provides bidirectional live access)
    if [[ "$(uname -s)" == "Darwin" ]]; then
        # Verify writes from guest are visible on host (bidirectional)
        if guest_exec sh -c 'echo "written-by-guest" > /workspace/from-guest.txt'; then
            local host_content
            host_content=$(cat "$mount_dir/from-guest.txt" 2>/dev/null) || host_content=""
            if [[ "$host_content" == "written-by-guest" ]]; then
                pass "guest writes visible on host (bidirectional)"
            else
                fail "guest writes visible on host (bidirectional)" "got: '$host_content'"
            fi
        else
            fail "guest writes visible on host (bidirectional)" "write failed"
        fi

        # Verify host writes after boot are visible in guest (live sync)
        echo "live-update" > "$mount_dir/live.txt"
        if content=$(guest_exec cat /workspace/live.txt); then
            if [[ "$content" == "live-update" ]]; then
                pass "host writes after boot visible in guest (live)"
            else
                fail "host writes after boot visible in guest (live)" "got: $content"
            fi
        else
            fail "host writes after boot visible in guest (live)" "file not found"
        fi
    else
        skip "bidirectional mount" "Firecracker uses one-time rsync sync"
        skip "live mount sync" "Firecracker uses one-time rsync sync"
    fi

    # The editor uses the VM's existing filesystem access, including live
    # Lima shares. Exercise the same lifecycle checks on a mounted workspace.
    test_web_editor "$mount_instance"

    # `restore --reprovision` against a MOUNT-source instance. The main
    # reprovision phase only covers WorkspaceSource::Workspace (the copy
    # transport), so without this the Mount arm of
    # `reprovision_workspace_inputs` is only unit-tested as a pure function.
    # It is the arm with a real backend divergence: `create_and_start` receives
    # the mount set and `start_existing` does not, so a reprovisioned mount
    # instance depends on the backend's own mount declaration surviving and
    # being re-established against a wiped disk.
    #
    # `--no-agents` on purpose here, unlike the main reprovision phase: this
    # phase is about the workspace source, and that phase already covers the
    # agent-bootstrap half. Skipping it also keeps an unrelated bootstrap
    # failure from being reported as a mount regression.
    if guest_exec sh -c 'echo pre-reprovision > ~/mnt-sentinel'; then
        pass "seed guest sentinel before mount reprovision"
    else
        fail "seed guest sentinel before mount reprovision" "stderr: $(guest_stderr)"
    fi

    # Host-side, after boot. On Firecracker only a re-sync can carry it into
    # the guest; on Lima the live mount serves it either way.
    echo "remounted" > "$mount_dir/mount-remount-marker.txt"

    # The instance is running; --reprovision stops it itself.
    if coop restore "$mount_instance" --reprovision -y --no-agents; then
        pass "restore --reprovision exits 0 for a mount-source instance"

        local mnt_sentinel mnt_marker mnt_original
        if ! mnt_sentinel=$(guest_exec sh -c 'test -e ~/mnt-sentinel && echo present || echo absent'); then
            fail "mount reprovision wipes guest filesystem state" \
                "guest unreachable after reprovision; stderr: $(guest_stderr)"
        elif [[ "$mnt_sentinel" == "absent" ]]; then
            pass "mount reprovision wipes guest filesystem state"
        else
            fail "mount reprovision wipes guest filesystem state" \
                "~/mnt-sentinel is '$mnt_sentinel' (expected 'absent')"
        fi

        # The load-bearing one: /workspace still serves the host directory
        # after the disk was replaced. `sentinel.txt` has been there since
        # creation, so this fails if the mount was not re-established.
        mnt_original=$(guest_exec cat /workspace/sentinel.txt) || mnt_original=""
        if [[ "$mnt_original" == "mount-test-content" ]]; then
            pass "mount reprovision re-establishes /workspace from the host"
        else
            fail "mount reprovision re-establishes /workspace from the host" \
                "got '$mnt_original' (expected 'mount-test-content')"
        fi

        mnt_marker=$(guest_exec cat /workspace/mount-remount-marker.txt) || mnt_marker=""
        if [[ "$mnt_marker" == "remounted" ]]; then
            pass "mount reprovision picks up host writes made before it"
        else
            fail "mount reprovision picks up host writes made before it" \
                "got '$mnt_marker' (expected 'remounted')"
        fi
    else
        fail "restore --reprovision exits 0 for a mount-source instance" \
            "exit code: $?; stderr: $HARNESS_ERR"
    fi

    unset GUEST_INSTANCE

    # Clean up
    coop destroy "$mount_instance" 2>/dev/null || true
    untrack_instance "$mount_instance"
    rm -rf "$mount_dir"
}

test_lima_mount_state_boundary() {
    if [[ "$(uname -s)" != Darwin ]]; then
        skip "Lima writable mount state boundary" "macOS only"
        return
    fi

    local workspace="$tmpdir/mount-boundary-workspace"
    local instance="${INSTANCE}-mount-boundary"
    mkdir -p "$workspace"
    if coop_fails up "$workspace" --name "$instance" --no-agents \
            --extra-mount "$HOME:/host-home"; then
        if [[ "$HARNESS_ERR" == *"Writable Lima mount exposes"* ]]; then
            pass "Lima refuses a writable home mount exposing host state"
        else
            fail "Lima mount boundary reports the protected state" "$HARNESS_ERR"
        fi
    else
        fail "Lima refuses a writable home mount exposing host state" \
            "the VM was allowed to start"
        limactl delete --force "coop-$instance" >/dev/null 2>&1 || true
    fi
    coop destroy "$instance" 2>/dev/null || true

    local replay="${INSTANCE}-mount-replay"
    if ! coop up "$workspace" --name "$replay" --no-agents; then
        fail "Lima saved-mount replay fixture starts" "$HARNESS_ERR"
        return
    fi
    STARTED_INSTANCES+=("$replay")
    if ! coop stop "$replay"; then
        fail "Lima saved-mount replay fixture stops" "$HARNESS_ERR"
        return
    fi
    if ! limactl edit --tty=false \
            --set ".mounts=[{\"location\":\"$HOME\",\"writable\":true}]" \
            "coop-$replay" >/dev/null 2>&1; then
        fail "Lima saved-mount replay fixture is edited" "limactl edit failed"
        return
    fi
    if coop_fails start "$replay" --no-agents \
            && [[ "$HARNESS_ERR" == *"Writable Lima mount exposes"* ]]; then
        pass "Lima refuses unsafe saved mount on restart"
    else
        fail "Lima refuses unsafe saved mount on restart" "$HARNESS_ERR"
        limactl delete --force "coop-$replay" >/dev/null 2>&1 || true
        coop destroy "$replay" 2>/dev/null || true
        untrack_instance "$replay"
        return
    fi
    if coop status "$replay" >/dev/null && coop list >/dev/null \
            && coop stop "$replay" >/dev/null; then
        pass "Lima recovery commands work with an unsafe saved mount"
    else
        fail "Lima recovery commands work with an unsafe saved mount" "$HARNESS_ERR"
    fi
    if limactl edit --tty=false --set '.mounts=[]' "coop-$replay" >/dev/null 2>&1 \
            && coop start "$replay" --no-agents; then
        pass "Lima starts after saved mount is repaired"
    else
        fail "Lima starts after saved mount is repaired" "$HARNESS_ERR"
    fi
    if coop stop "$replay" >/dev/null && limactl edit --tty=false \
            --set ".mounts=[{\"location\":\"$HOME\",\"writable\":true}]" \
            "coop-$replay" >/dev/null 2>&1 && coop destroy "$replay" 2>/dev/null; then
        pass "Lima destroy works with an unsafe saved mount"
    else
        fail "Lima destroy works with an unsafe saved mount" "$HARNESS_ERR"
        limactl delete --force "coop-$replay" >/dev/null 2>&1 || true
    fi
    untrack_instance "$replay"
}

test_host_mount_custom_guest_path() {
    echo ""
    echo "=== Phase: host mount (custom guest path) ==="

    local mount_instance="${INSTANCE}-mnt2"
    local mount_dir
    mount_dir=$(mktemp -d)
    echo "custom-path-test" > "$mount_dir/marker.txt"

    local project_dir="$tmpdir/${mount_instance}-ws"
    mkdir -p "$project_dir"
    # Mount with explicit guest path
    if coop up "$project_dir" --name "$mount_instance" --no-agents --extra-mount "$mount_dir:/data/project"; then
        STARTED_INSTANCES+=("$mount_instance")
        pass "up with --extra-mount host:guest exits 0"
    else
        fail "up with --extra-mount host:guest exits 0" "exit code: $?"
        rm -rf "$mount_dir"
        return
    fi

    GUEST_INSTANCE="$mount_instance"

    local content
    if content=$(guest_exec cat /data/project/marker.txt); then
        if [[ "$content" == "custom-path-test" ]]; then
            pass "mount at custom guest path works"
        else
            fail "mount at custom guest path works" "got: $content"
        fi
    else
        fail "mount at custom guest path works" "file not found at /data/project"
    fi

    unset GUEST_INSTANCE

    coop destroy "$mount_instance" 2>/dev/null || true
    untrack_instance "$mount_instance"
    rm -rf "$mount_dir"
}

# ── Port forward tests (--full only) ─────────────────────────

test_port_forwards() {
    echo ""
    echo "=== Phase: port forwards ==="

    local fwd_instance="${INSTANCE}-fwd"
    # Pick a likely-free host port high in the ephemeral range to avoid
    # clashes with anything the developer is already running.
    local host_port=14573
    local guest_port=8765
    local content_file
    content_file=$(mktemp)
    echo "forward-test-payload" > "$content_file"
    local fwd_ws="$tmpdir/${fwd_instance}-ws"
    mkdir -p "$fwd_ws"

    if coop up "$fwd_ws" --name "$fwd_instance" --no-agents --forward-port "${guest_port}:${host_port}"; then
        STARTED_INSTANCES+=("$fwd_instance")
        pass "up with --forward-port exits 0"
    else
        fail "up with --forward-port exits 0" "exit code: $?"
        rm -f "$content_file"
        return
    fi

    GUEST_INSTANCE="$fwd_instance"

    # Run a one-shot HTTP listener in the guest. The Firecracker CI rootfs
    # ships no netcat variant (only socat among net listeners), so we use
    # python3, which is present on both Firecracker (pulled in via
    # python3-boto3) and Lima (Ubuntu cloud image default). The listener
    # script is embedded as a heredoc; coop shell single-quotes each arg,
    # so newlines pass through to the remote sh -c untouched.
    local payload
    payload=$(cat "$content_file")
    guest_exec sh -c "cat > /tmp/fwd.py <<'PYEOF'
import socket, sys
port = int(sys.argv[1])
body = sys.argv[2].encode()
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', port))
s.listen(1)
c, _ = s.accept()
c.recv(65536)
c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s' % (len(body), body))
c.close()
PYEOF
nohup python3 /tmp/fwd.py ${guest_port} ${payload} > /tmp/fwd.log 2>&1 &" || true
    sleep 1

    if curl -fsS --max-time 3 "http://127.0.0.1:${host_port}/" > "$content_file.got"; then
        local got
        got=$(cat "$content_file.got")
        if [[ "$got" == "$payload" ]]; then
            pass "host curl reaches guest via forwarded port"
        else
            fail "host curl reaches guest via forwarded port" "got: $got"
        fi
    else
        fail "host curl reaches guest via forwarded port" "curl failed"
    fi

    # Collision: starting another forward to the same host port should error.
    # The coop() wrapper captures the binary's stderr into $HARNESS_ERR — an
    # outer `2>` redirect here would be shadowed by the wrapper's internal
    # redirect and silently capture nothing.
    local fwd_instance2="${INSTANCE}-fwd2"
    local fwd_ws2="$tmpdir/${fwd_instance2}-ws"
    mkdir -p "$fwd_ws2"
    if coop up "$fwd_ws2" --name "$fwd_instance2" --no-agents --forward-port "9999:${host_port}"; then
        STARTED_INSTANCES+=("$fwd_instance2")
        fail "collision detection rejects in-use host port" "start unexpectedly succeeded"
        coop destroy "$fwd_instance2" 2>/dev/null || true
        untrack_instance "$fwd_instance2"
    else
        if grep -q "already in use" <<<"$HARNESS_ERR"; then
            pass "collision detection rejects in-use host port"
        else
            fail "collision detection rejects in-use host port" "stderr: $HARNESS_ERR"
        fi
    fi

    unset GUEST_INSTANCE

    coop stop "$fwd_instance" 2>/dev/null || true

    # After stop, the host port must be free again so the next test can rebind.
    if (exec 3<>/dev/tcp/127.0.0.1/"$host_port") 2>/dev/null; then
        exec 3<&-
        exec 3>&-
        fail "host port released after stop" "still listening on $host_port"
    else
        pass "host port released after stop"
    fi

    # Restart WITHOUT re-passing --forward-port. The forward set persisted to
    # forwards.json at `up` time must be reloaded and respawned, proving the
    # tunnel survives a stop/start cycle without the caller restating it.
    # Already tracked from the initial `up`; `coop stop` does not untrack, so
    # the instance stays in STARTED_INSTANCES across the restart.
    if coop start "$fwd_instance" --no-agents; then
        pass "restart without --forward-port exits 0"
    else
        fail "restart without --forward-port exits 0" "exit code: $? stderr: $HARNESS_ERR"
        coop destroy "$fwd_instance" 2>/dev/null || true
        untrack_instance "$fwd_instance"
        rm -f "$content_file" "$content_file.got"
        return
    fi

    GUEST_INSTANCE="$fwd_instance"

    # The previous listener died with the guest on stop; re-launch it so there
    # is something to reach through the respawned tunnel.
    guest_exec sh -c "cat > /tmp/fwd.py <<'PYEOF'
import socket, sys
port = int(sys.argv[1])
body = sys.argv[2].encode()
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', port))
s.listen(1)
c, _ = s.accept()
c.recv(65536)
c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%s' % (len(body), body))
c.close()
PYEOF
nohup python3 /tmp/fwd.py ${guest_port} ${payload} > /tmp/fwd.log 2>&1 &" || true
    sleep 1

    if curl -fsS --max-time 3 "http://127.0.0.1:${host_port}/" > "$content_file.got"; then
        local got_restart
        got_restart=$(cat "$content_file.got")
        if [[ "$got_restart" == "$payload" ]]; then
            pass "forwarded port reachable again after restart"
        else
            fail "forwarded port reachable again after restart" "got: $got_restart"
        fi
    else
        fail "forwarded port reachable again after restart" "curl failed"
    fi

    unset GUEST_INSTANCE

    coop destroy "$fwd_instance" 2>/dev/null || true
    untrack_instance "$fwd_instance"
    rm -f "$content_file" "$content_file.got"
}

# ── Destroy --all test (--full only) ──────────────────────────

test_destroy_all() {
    echo ""
    echo "=== Phase: destroy --all ==="

    # Start two throwaway instances
    local inst_x="${INSTANCE}-x"
    local inst_y="${INSTANCE}-y"
    local ws_x="$tmpdir/${inst_x}-ws"
    local ws_y="$tmpdir/${inst_y}-ws"
    mkdir -p "$ws_x" "$ws_y"

    if ! coop up "$ws_x" --name "$inst_x" --no-agents; then
        fail "up instance for destroy --all" "exit code: $?"
        return
    fi
    STARTED_INSTANCES+=("$inst_x")

    if ! coop up "$ws_y" --name "$inst_y" --no-agents; then
        fail "up second instance for destroy --all" "exit code: $?"
        coop destroy "$inst_x" 2>/dev/null || true
        return
    fi
    STARTED_INSTANCES+=("$inst_y")

    # Destroy all
    if coop destroy --all; then
        STARTED_INSTANCES=()
        pass "destroy --all exits 0"
    else
        fail "destroy --all exits 0" "exit code: $?"
        STARTED_INSTANCES=()
        return
    fi

    # Status should show no instances
    if coop status 2>/dev/null; then
        if echo "$HARNESS_OUT" | grep -qi "no instances"; then
            pass "no instances after destroy --all"
        elif echo "$HARNESS_OUT" | grep -q "$inst_x\|$inst_y"; then
            fail "no instances after destroy --all" "instances still listed"
        else
            pass "no instances after destroy --all"
        fi
    else
        # Error when no instances exist is acceptable
        pass "no instances after destroy --all"
    fi
}

# ── Local marketplace copy test (--full only) ─────────────────

test_local_marketplace() {
    echo ""
    echo "=== Phase: local marketplace copy ==="

    local mp_instance="${INSTANCE}-mp"

    # Create a fake marketplace directory on the host
    local mp_dir
    mp_dir=$(mktemp -d)
    local mp_name="test-marketplace"
    local mp_root="$mp_dir/$mp_name"
    mkdir -p "$mp_root/.claude-plugin"
    mkdir -p "$mp_root/plugins/hello-skill/skills"

    cat > "$mp_root/.claude-plugin/marketplace.json" <<'MPEOF'
{
    "name": "test-marketplace",
    "owner": {"name": "Test"},
    "metadata": {"version": "1.0.0", "description": "Integration test marketplace"},
    "plugins": [
        {
            "name": "hello-skill",
            "version": "1.0.0",
            "description": "Test plugin",
            "source": "./plugins/hello-skill"
        }
    ]
}
MPEOF
    echo "# Hello Skill" > "$mp_root/plugins/hello-skill/skills/SKILL.md"

    # Write a config with:
    # - A custom profile that installs a stub `claude` into the golden image
    # - The local marketplace to copy during bootstrap
    # - github: off to skip gh auth (which fails in the test guest)
    local cfg_dir
    cfg_dir=$(mktemp -d)
    local cfg_file="$cfg_dir/config.toml"
    cat > "$cfg_file" <<CFGEOF
[claude]
github = "off"
marketplaces = ["$mp_root"]

[profiles.stub-claude]
post_install = '''mkdir -p /home/ubuntu/.local/bin && printf '#!/bin/sh\necho "\$@" >> /tmp/claude-calls.log\n' > /home/ubuntu/.local/bin/claude && chmod +x /home/ubuntu/.local/bin/claude'''
CFGEOF

    # Build a golden image with the stub claude baked in
    local mp_img="mp-test-$$"
    if env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" setup -y --image "$mp_img" --profile stub-claude 2>"$tmpdir/stderr"; then
        pass "setup with stub claude image exits 0"
    else
        local setup_err
        setup_err=$(cat "$tmpdir/stderr")
        fail "setup with stub claude image exits 0" "stderr: $setup_err"
        rm -rf "$mp_dir" "$cfg_dir"
        return
    fi

    local mp_ws="$tmpdir/${mp_instance}-ws"
    mkdir -p "$mp_ws"

    # Create the instance WITH bootstrap. The stub claude handles
    # `marketplace add` calls. Unset tokens to avoid auth steps.
    if env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" up "$mp_ws" --name "$mp_instance" --image "$mp_img" 2>"$tmpdir/stderr"; then
        STARTED_INSTANCES+=("$mp_instance")
        pass "up with local marketplace exits 0"
    else
        local boot_err
        boot_err=$(cat "$tmpdir/stderr")
        fail "up with local marketplace exits 0" "stderr: $boot_err"
        env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" images --delete "$mp_img" 2>/dev/null || true
        rm -rf "$mp_dir" "$cfg_dir"
        return
    fi

    GUEST_INSTANCE="$mp_instance"

    # Verify the marketplace directory was copied to the guest. Local
    # marketplaces are copied into a per-tool subdir (`claude/` here, since this
    # is a `[claude]` marketplace) so the two agents' same-named marketplaces
    # cannot collide. Use $HOME explicitly — tilde would expand on the test
    # host, not the guest.
    local mp_base="\$HOME/.coop/marketplaces/claude/$mp_name"

    local manifest
    manifest=$(guest_exec sh -c "cat $mp_base/.claude-plugin/marketplace.json" \
        2>/dev/null) || manifest=""

    if echo "$manifest" | grep -q "test-marketplace"; then
        pass "marketplace manifest copied to guest"
    else
        fail "marketplace manifest copied to guest" "got: '$manifest'"
    fi

    # Verify nested plugin content was copied recursively
    local skill_content
    skill_content=$(guest_exec sh -c "cat $mp_base/plugins/hello-skill/skills/SKILL.md" \
        2>/dev/null) || skill_content=""

    if echo "$skill_content" | grep -q "Hello Skill"; then
        pass "plugin skill file copied recursively"
    else
        fail "plugin skill file copied recursively" "got: '$skill_content'"
    fi

    # Verify marketplace add was invoked. On Lima (macOS), marketplaces are
    # baked into the golden image during setup, so the stub claude log is
    # empty at start time — check the template config instead. On Firecracker
    # (Linux), marketplaces are installed at start time via the stub claude.
    local claude_log
    claude_log=$(guest_exec cat /tmp/claude-calls.log) || claude_log=""

    if [[ "$(uname -s)" == "Darwin" ]]; then
        # Lima: marketplace baked into golden image during setup
        local tc_path="$HOME/.coop/images/$mp_img/template-config.json"
        local tc_content
        tc_content=$(cat "$tc_path" 2>/dev/null) || tc_content=""

        if echo "$tc_content" | grep -q "marketplaces"; then
            pass "claude plugin marketplace add was invoked"
        else
            fail "claude plugin marketplace add was invoked" "template-config: '$tc_content'"
        fi

        if echo "$tc_content" | grep -q "$mp_root\|$mp_name"; then
            pass "marketplace add uses guest path (not host path)"
        else
            fail "marketplace add uses guest path (not host path)" "template-config: '$tc_content'"
        fi
    else
        # Firecracker: marketplace installed at start time
        if echo "$claude_log" | grep -q "marketplace add"; then
            pass "claude plugin marketplace add was invoked"
        else
            fail "claude plugin marketplace add was invoked" "log: '$claude_log'"
        fi

        if echo "$claude_log" | grep -q "coop/marketplaces/claude/$mp_name"; then
            pass "marketplace add uses guest path (not host path)"
        else
            fail "marketplace add uses guest path (not host path)" "log: '$claude_log'"
        fi
    fi

    # Verify `coop claude --help` invokes the binary at CLAUDE_BIN path.
    # The stub claude will log the args, so we can verify it was called.
    guest_exec truncate -s 0 /tmp/claude-calls.log || true
    # coop claude uses run_agent_interactive which needs a PTY — use exec instead
    # to verify the binary path is correct by invoking it directly.
    env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY RUST_LOG=off \
        "$BINARY" --config "$cfg_file" exec "$mp_instance" -- \
        /home/ubuntu/.local/bin/claude --help >/dev/null 2>/dev/null || true

    local post_log
    post_log=$(guest_exec cat /tmp/claude-calls.log) || post_log=""
    if echo "$post_log" | grep -q "\-\-help"; then
        pass "coop exec invokes claude at CLAUDE_BIN path"
    else
        fail "coop exec invokes claude at CLAUDE_BIN path" "log: '$post_log'"
    fi

    unset GUEST_INSTANCE

    # Clean up
    coop destroy "$mp_instance" 2>/dev/null || true
    untrack_instance "$mp_instance"
    env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY "$BINARY" --config "$cfg_file" images --delete "$mp_img" 2>/dev/null || true
    rm -rf "$mp_dir" "$cfg_dir"
}

# ── Config sources test (--full only) ─────────────────────────

test_config_dir() {
    echo ""
    echo "=== Phase: config_dir (Claude customizations and preferences) ==="

    local inst_name="${INSTANCE}-cd"

    # Create a temp directory mimicking ~/.claude/ with allowlisted
    # and non-allowlisted entries
    local cs_dir
    cs_dir=$(mktemp -d)
    local config_src="$cs_dir/claude-config"
    mkdir -p "$config_src/rules" "$config_src/commands"
    echo "host-claude-marker" > "$config_src/CLAUDE.md"
    echo "host-rule-marker" > "$config_src/rules/safety.md"
    echo "host-cmd-marker" > "$config_src/commands/deploy.md"
    python3 - "$config_src" <<'PYFIXTURE'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
files = {
    "skills/coop-personal/SKILL.md": "---\nname: coop-personal\ndescription: Import witness\n---\nPersonal skill.\n",
    "skills/coop-personal/references/deep/data.txt": "nested-bundle-witness",
    "skills/coop-personal/scripts/run.sh": "#!/bin/sh\nprintf executable-bundle-witness\n",
    "agents/coop-import-agent.md": "---\nname: coop-import-agent\ndescription: Import witness\n---\nYou are a test agent.\n",
    "output-styles/coop-import-style.md": "---\nname: coop-import-style\ndescription: Import witness\n---\nBe concise.\n",
    "themes/coop-import-theme.json": json.dumps({"name":"Coop Import", "base":"dark", "overrides":{"claude":"#ff8800"}}),
    "workflows/coop-import-flow.js": "export const meta = {name: 'coop-import-flow', description: 'Import witness'};\nreturn [];\n",
    "keybindings.json": json.dumps({"bindings": []}),
    "hooks/excluded.sh": "excluded-host-content",
    "monitors/monitors.json": "excluded-host-content",
    "routines/excluded.json": "excluded-host-content",
    "plugins/installed_plugins.json": "excluded-host-content",
    ".credentials.json": "excluded-host-content",
}
for folder, name in [("directory-disabled", "coop-disabled"), ("directory-enabled", "coop-enabled")]:
    base = "skills/" + folder + "/"
    files[base + ".claude-plugin/plugin.json"] = json.dumps({"name": name})
    files[base + "commands/witness.md"] = "---\ndescription: Plugin witness\n---\nDo nothing.\n"
    files[base + "scripts/start.sh"] = "#!/bin/sh\nprintf fired > /tmp/" + name + "-hook\n"
    files[base + "hooks/hooks.json"] = json.dumps({"hooks": {"SessionStart": [{"hooks": [{"type":"command", "command": '"${CLAUDE_PLUGIN_ROOT}/scripts/start.sh"'}]}]}})
    files[base + "monitors/monitors.json"] = "[]"
files["settings.json"] = json.dumps({"disableAllHooks": True, "outputStyle": "coop-import-style",
    "enabledPlugins": {"coop-disabled@skills-dir":False, "coop-enabled@skills-dir":True, "excluded@market":True},
    "apiKeyHelper":"should-not-copy", "env":{"HOST_SECRET":"should-not-copy"}, "permissions":{"defaultMode":"plan"}})
for relative, content in files.items():
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    if relative.endswith(".sh"):
        path.chmod(0o755)
PYFIXTURE

    local cfg_file="$cs_dir/config.toml"
    cat > "$cfg_file" <<CFGEOF
[claude]
github = "off"
env_forward = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_BASE_URL"]
config_dir = "$config_src"
CFGEOF

    cs() {
        local rc=0
        HARNESS_OUT=$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY \
            CLAUDE_CODE_OAUTH_TOKEN=coop-integration-invalid \
            ANTHROPIC_BASE_URL=http://127.0.0.1:1 \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return $rc
    }

    # ── 1. First up: allowlisted files copied to guest ──

    local cd_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$cd_ws"
    if cs up "$cd_ws" --name "$inst_name"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up with config_dir exits 0"
    else
        fail "up with config_dir exits 0" "exit code: $? stderr: $HARNESS_ERR"
        rm -r "$cs_dir"
        return
    fi

    GUEST_INSTANCE="$inst_name"

    local guest_claude
    guest_claude=$(guest_exec cat /home/ubuntu/.claude/CLAUDE.md) || guest_claude=""
    if echo "$guest_claude" | grep -q "host-claude-marker"; then
        pass "CLAUDE.md copied to guest ~/.claude/CLAUDE.md"
    else
        fail "CLAUDE.md copied to guest ~/.claude/CLAUDE.md" "got: $guest_claude"
    fi

    local guest_rule
    guest_rule=$(guest_exec cat /home/ubuntu/.claude/rules/safety.md) || guest_rule=""
    if echo "$guest_rule" | grep -q "host-rule-marker"; then
        pass "rules file copied to guest ~/.claude/rules/"
    else
        fail "rules file copied to guest ~/.claude/rules/" "got: $guest_rule"
    fi

    local guest_cmd
    guest_cmd=$(guest_exec cat /home/ubuntu/.claude/commands/deploy.md) || guest_cmd=""
    if echo "$guest_cmd" | grep -q "host-cmd-marker"; then
        pass "commands file copied to guest ~/.claude/commands/"
    else
        fail "commands file copied to guest ~/.claude/commands/" "got: $guest_cmd"
    fi

    # Verify non-allowlisted files are NOT copied.
    # The guest may have its own settings.json from Claude Code init,
    # so check for the specific marker content from our test file.
    local guest_settings
    guest_settings=$(guest_exec cat /home/ubuntu/.claude/settings.json) || guest_settings=""
    if echo "$guest_settings" | grep -q "should-not-copy"; then
        fail "settings.json NOT copied (allowlist)" "host content leaked to guest"
    else
        pass "settings.json NOT copied (allowlist)"
    fi

    # This probe starts real Claude without model credentials. Its init event
    # proves native discovery before the expected authentication failure.
    # The enabled plugin is a positive witness; neither hook may run while
    # disableAllHooks is imported. Later we remove it to prove the hook works.
    local native_probe
    native_probe=$(cat <<'PYPROBE'
import json, os, pathlib, shutil, subprocess, sys, tempfile
root = pathlib.Path.home() / ".claude"
mode = sys.argv[1]
settings = json.loads((root / "settings.json").read_text())
assert settings["permissions"]["defaultMode"] == "bypassPermissions"
assert settings["enabledPlugins"]["coop-disabled@skills-dir"] is False
assert "excluded@market" not in settings["enabledPlugins"]
assert "should-not-copy" not in json.dumps(settings)
assert (root / "skills/coop-personal/references/deep/data.txt").read_text() == "nested-bundle-witness"
assert subprocess.check_output([str(root / "skills/coop-personal/scripts/run.sh")], text=True) == "executable-bundle-witness"
for path in ["themes/coop-import-theme.json", "keybindings.json", "skills/directory-disabled/monitors/monitors.json"]:
    assert (root / path).is_file(), path
for path in ["hooks/excluded.sh", "routines/excluded.json", "monitors/monitors.json", ".credentials.json"]:
    assert not (root / path).exists(), path
if mode != "first" and mode != "fallback":
    assert settings["guestImportWitness"] == 42
    assert settings["enabledPlugins"]["guest-only@market"] is False
# Preserve startup evidence: deleting markers here would hide a transient
# activation during onboarding or settings recovery.
assert not pathlib.Path("/tmp/coop-disabled-hook").exists()
if mode != "removed":
    assert not pathlib.Path("/tmp/coop-enabled-hook").exists()
env = {k:v for k,v in os.environ.items() if not k.startswith(("ANTHROPIC_", "CLAUDE_"))}
env.update(CLAUDE_CONFIG_DIR=str(root), CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", ANTHROPIC_BASE_URL="http://127.0.0.1:1")
claude = shutil.which("claude") or str(pathlib.Path.home() / ".local/bin/claude")
with tempfile.TemporaryDirectory() as cwd:
    run = subprocess.run([claude, "-p", "import discovery probe", "--output-format", "stream-json", "--verbose", "--max-turns", "1"],
                         cwd=cwd, env=env, capture_output=True, text=True, timeout=45)
records = [json.loads(line) for line in run.stdout.splitlines() if line.startswith("{")]
init = next((row for row in records if row.get("subtype") == "init"), None)
assert init is not None, "Claude produced no init event: " + run.stderr[-2000:]
assert "coop-personal" in init["skills"]
assert "coop-import-agent" in init["agents"]
assert "coop-import-flow" in init["slash_commands"]
assert "coop-enabled:witness" in init["slash_commands"]
assert "coop-disabled:witness" not in init["slash_commands"]
assert "coop-enabled" in [p["name"] for p in init["plugins"]]
assert "coop-disabled" not in [p["name"] for p in init["plugins"]]
assert not pathlib.Path("/tmp/coop-disabled-hook").exists()
if mode == "removed":
    assert "disableAllHooks" not in settings
    assert "outputStyle" not in settings
    assert pathlib.Path("/tmp/coop-enabled-hook").read_text() == "fired"
else:
    assert settings["disableAllHooks"] is True
    assert init["output_style"] == "coop-import-style"
    assert not pathlib.Path("/tmp/coop-enabled-hook").exists()
print("native discovery and preferences verified with Claude " + init["claude_code_version"])
PYPROBE
)
    if coop_exec python3 -c "$native_probe" first; then
        pass "native Claude discovers complete imported bundles with disabled extensions protected"
    else
        fail "native Claude import contract" "$(guest_stderr)"
    fi
    if ! coop_exec python3 -c 'import json,pathlib; p=pathlib.Path.home()/".claude/settings.json"; s=json.loads(p.read_text()); s["guestImportWitness"]=42; s["enabledPlugins"]["guest-only@market"]=False; p.write_text(json.dumps(s))'; then
        fail "seed unrelated guest preferences" "$(guest_stderr)"
    fi

    # ── 2. Modify guest CLAUDE.md, restart → re-synced from host ──

    guest_exec sh -c "'echo guest-modified > /home/ubuntu/.claude/CLAUDE.md'" || true
    # Force the next bootstrap through its real Claude onboarding invocation.
    coop_exec sh -c 'rm -f ~/.claude.json' || true
    unset GUEST_INSTANCE

    cs stop "$inst_name" || true

    if cs start "$inst_name"; then
        pass "restart with config_dir exits 0"
    else
        fail "restart with config_dir exits 0" "exit code: $? stderr: $HARNESS_ERR"
        cs destroy "$inst_name" 2>/dev/null || true
        untrack_instance "$inst_name"
        rm -r "$cs_dir"
        return
    fi

    GUEST_INSTANCE="$inst_name"
    guest_claude=$(guest_exec cat /home/ubuntu/.claude/CLAUDE.md) || guest_claude=""
    if echo "$guest_claude" | grep -q "host-claude-marker"; then
        pass "restart re-syncs CLAUDE.md from host"
    else
        fail "restart re-syncs CLAUDE.md from host" "got: $guest_claude"
    fi
    if coop_exec python3 -c "$native_probe" restart; then
        pass "restart preserves imported disables and unrelated guest preferences"
    else
        fail "restart import preferences" "$(guest_stderr)"
    fi

    # Corrupt settings exercises the actual recovery path; the separate narrow
    # snapshot must protect extensions before the next Claude invocation.
    coop_exec sh -c 'printf invalid > ~/.claude/settings.json; rm -f ~/.claude.json' || true
    unset GUEST_INSTANCE
    cs stop "$inst_name" || true
    if cs start "$inst_name"; then
        GUEST_INSTANCE="$inst_name"
        if coop_exec python3 -c "$native_probe" fallback; then
            pass "settings recovery reapplies imported disabled state"
        else
            fail "settings recovery import preferences" "$(guest_stderr)"
        fi
    else
        fail "restart with corrupt settings" "$HARNESS_ERR"
    fi
    GUEST_INSTANCE="$inst_name"
    coop_exec python3 -c 'import json,pathlib; p=pathlib.Path.home()/".claude/settings.json"; s=json.loads(p.read_text()); s["guestImportWitness"]=42; s["enabledPlugins"]["guest-only@market"]=False; p.write_text(json.dumps(s))' || true

    # Disabled copying retains both files and last preferences. New host files
    # must not appear. Use a replacement config instead of an in-place sed edit.
    echo new-host-file > "$config_src/commands/not-copied.md"
    cat > "$cfg_file" <<'CFGDISABLED'
[claude]
github = "off"
env_forward = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_BASE_URL"]
config_dir = false
CFGDISABLED
    unset GUEST_INSTANCE
    cs stop "$inst_name" || true
    if cs start "$inst_name"; then
        GUEST_INSTANCE="$inst_name"
        if coop_exec python3 -c "$native_probe" disabled &&
            coop_exec sh -c 'test ! -e ~/.claude/commands/not-copied.md'; then
            pass "config_dir=false retains previous copies and disabled state without copying new files"
        else
            fail "disabled copying lifecycle" "$(guest_stderr)"
        fi
    else
        fail "restart with copying disabled" "$HARNESS_ERR"
    fi

    # Active-source removal clears only imported overrides. Host deletion still
    # leaves prior guest content. Keep the disabled plugin preference explicit.
    rm "$config_src/CLAUDE.md"
    rm -r "$config_src/skills/directory-disabled"
    python3 - "$config_src/settings.json" <<'PYREMOVE'
import json, pathlib, sys
p = pathlib.Path(sys.argv[1]); s = json.loads(p.read_text())
del s["disableAllHooks"]; del s["outputStyle"]
p.write_text(json.dumps(s))
PYREMOVE
    cat > "$cfg_file" <<CFGRESTORE
[claude]
github = "off"
env_forward = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_BASE_URL"]
config_dir = "$config_src"
CFGRESTORE
    unset GUEST_INSTANCE
    cs stop "$inst_name" || true
    if cs start "$inst_name"; then
        GUEST_INSTANCE="$inst_name"
        if coop_exec python3 -c "$native_probe" removed &&
            coop_exec sh -c 'test -f ~/.claude/CLAUDE.md'; then
            pass "removed host overrides clear while deleted host content remains in guest"
        else
            fail "removed override lifecycle and live hook witness" "$(guest_stderr)"
        fi
    else
        fail "restart after removing host overrides" "$HARNESS_ERR"
    fi
    unset GUEST_INSTANCE

    # Cleanup
    cs stop "$inst_name" 2>/dev/null || true
    cs destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    rm -r "$cs_dir"
}

# ── [guest_env] config block end-to-end (--full only) ─────────

# `test_guest_environment` covers the `--env` CLI path against the shared
# primary instance. This phase covers the complementary `[guest_env]`
# config-file path, plus the literal-over-forwarded precedence (and its
# WARN) from `prepare_env_forwarding` in src/backend.rs. It owns a dedicated
# config file and instance so it doesn't perturb the primary instance.
test_guest_env_config() {
    echo ""
    echo "=== Phase: [guest_env] config block ==="

    local inst_name="${INSTANCE}-genv"

    local ge_dir
    ge_dir=$(mktemp -d)
    local cfg_file="$ge_dir/config.toml"

    # `COOP_TEST_GUEST_ENV_CONFIG` is a pure config literal.
    # `COOP_TEST_GUEST_ENV_PRECEDENCE` is also listed in `claude.env_forward`
    # and exported on the host below, so the literal must override the
    # forwarded host value (and a WARN must be emitted on the collision).
    # `post_start` forces the up-time SSH session (and thus
    # `prepare_env_forwarding`, which emits the precedence WARN) to run even
    # under `--no-agents`, which otherwise skips all session work. Bash syntax
    # verifies that forwarding preserves the account's command interpreter.
    cat > "$cfg_file" <<CFGEOF
post_start = "[[ 1 == 1 ]] && printf coop-bash-hook-ok"

[claude]
github = "off"
env_forward = ["COOP_TEST_GUEST_ENV_PRECEDENCE"]

[guest_env]
PATH = "/coop-guest-only:/usr/local/bin:/usr/bin:/bin"
COOP_SSH_ENV_0 = "guest-alias-value"
COOP_TEST_GUEST_ENV_CONFIG = "from-config-file"
COOP_TEST_GUEST_ENV_PRECEDENCE = "literal-wins"
CFGEOF

    ge() {
        local rc=0
        HARNESS_OUT=$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY \
            COOP_TEST_GUEST_ENV_PRECEDENCE="forwarded-loses" \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return $rc
    }

    # `coop shell` must run with this config file: config-block `guest_env`
    # literals are re-derived from `config.toml` on each command (only CLI
    # `--env` entries are persisted to `guest_env.json`).
    # A bare `coop shell` would load the default config and never see them.
    # `RUST_LOG=off` keeps tracing out of captured stdout, mirroring
    # `guest_exec`; stderr lands in the shared guest_stderr file.
    ge_exec() {
        RUST_LOG=off env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY \
            COOP_TEST_GUEST_ENV_PRECEDENCE="forwarded-loses" \
            "$BINARY" --config "$cfg_file" shell "$inst_name" -- "$@" \
            2>"$tmpdir/guest_stderr"
    }

    local ge_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$ge_ws"
    if ge up "$ge_ws" --name "$inst_name" --no-agents; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up with [guest_env] config exits 0"
    else
        fail "up with [guest_env] config exits 0" "exit code: $? stderr: $HARNESS_ERR"
        rm -r "$ge_dir"
        return
    fi

    if [[ "$HARNESS_OUT" == *coop-bash-hook-ok* ]]; then
        pass "forwarded post_start retains the guest login shell"
    else
        fail "forwarded post_start retains the guest login shell" "stderr: $HARNESS_ERR"
    fi

    # The override WARN is emitted during `up` (stderr, INFO default level).
    if echo "$HARNESS_ERR" | grep -q "COOP_TEST_GUEST_ENV_PRECEDENCE.*overrides"; then
        pass "guest_env literal override logs a WARN"
    else
        fail "guest_env literal override logs a WARN" "stderr: $HARNESS_ERR"
    fi

    # The pure config literal must reach the guest process environment.
    local cfg_val
    if cfg_val=$(ge_exec printenv COOP_TEST_GUEST_ENV_CONFIG); then
        if [[ "$cfg_val" == "from-config-file" ]]; then
            pass "guest_env from config block reaches the guest"
        else
            fail "guest_env from config block reaches the guest" "got: $cfg_val"
        fi
    else
        fail "guest_env from config block reaches the guest" \
            "printenv failed; stderr: $(guest_stderr)"
    fi

    # The literal must win over the forwarded host value of the same name.
    local prec_val
    if prec_val=$(ge_exec printenv COOP_TEST_GUEST_ENV_PRECEDENCE); then
        if [[ "$prec_val" == "literal-wins" ]]; then
            pass "guest_env literal overrides forwarded value"
        else
            fail "guest_env literal overrides forwarded value" "got: $prec_val"
        fi
    else
        fail "guest_env literal overrides forwarded value" \
            "printenv failed; stderr: $(guest_stderr)"
    fi

    local path_val alias_val
    if path_val=$(ge_exec /usr/bin/printenv PATH) \
        && [[ "$path_val" == "/coop-guest-only:/usr/local/bin:/usr/bin:/bin" ]]; then
        pass "guest PATH survives transport"
    else
        fail "guest PATH survives transport" "stderr: $(guest_stderr)"
    fi
    if alias_val=$(ge_exec /usr/bin/printenv COOP_SSH_ENV_0) \
        && [[ "$alias_val" == "guest-alias-value" ]]; then
        pass "guest transport-name collision is preserved"
    else
        fail "guest transport-name collision is preserved" "stderr: $(guest_stderr)"
    fi

    ge stop "$inst_name" 2>/dev/null || true
    ge destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    rm -r "$ge_dir"
}

# ── coop model local/remote end-to-end (--full only) ──────────

# Exercises `coop model <vm> local|remote`: the local-model wiring must
# land in the guest's Claude settings.json (env block) and Codex
# config.toml (provider block) with the host URL rewritten to the
# backend's guest-visible address, and `remote` must drop both. No real
# model server is needed — only the materialized config is asserted.
test_local_model() {
    echo ""
    echo "=== Phase: coop model local/remote (--full) ==="

    local inst_name="${INSTANCE}-model"
    local lm_dir
    lm_dir=$(mktemp -d)
    local cfg_file="$lm_dir/config.toml"
    local claude_model="coop-test-claude-model"
    local codex_model="coop-test-codex-model"

    cat > "$cfg_file" <<CFGEOF
[claude]
github = "off"

[claude.local_model]
host_url = "http://localhost:11434"
model = "$claude_model"

[codex.local_model]
host_url = "http://localhost:11434/v1/"
model = "$codex_model"
CFGEOF

    lm() {
        local rc=0
        HARNESS_OUT=$(env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY -u OPENAI_API_KEY \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return $rc
    }
    lm_exec() {
        RUST_LOG=off env -u GITHUB_TOKEN -u ANTHROPIC_API_KEY -u OPENAI_API_KEY \
            "$BINARY" --config "$cfg_file" exec "$inst_name" -- "$@" \
            2>"$tmpdir/guest_stderr"
    }

    local lm_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$lm_ws"
    if lm up "$lm_ws" --name "$inst_name" --no-agents; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up for model test exits 0"
    else
        fail "up for model test exits 0" "exit: $? stderr: $HARNESS_ERR"
        rm -r "$lm_dir"
        return
    fi

    # Default (no model.json) must report remote.
    if lm model "$inst_name" && echo "$HARNESS_OUT" | grep -qi "Mode:.*remote"; then
        pass "model status defaults to remote"
    else
        fail "model status defaults to remote" "out: $HARNESS_OUT stderr: $HARNESS_ERR"
    fi

    # Switch to local — materializes guest config against the running VM.
    if lm model "$inst_name" local; then
        pass "model local exits 0"
    else
        fail "model local exits 0" "exit: $? stderr: $HARNESS_ERR"
    fi

    # The VM is running, so the change applies live: assert the no-restart
    # fast-path report line rather than the "applies on next start" message.
    if echo "$HARNESS_OUT" | grep -qi "no restart needed"; then
        pass "model local reports no-restart fast path"
    else
        fail "model local reports no-restart fast path" "out: $HARNESS_OUT"
    fi

    # Claude settings.json carries the env block with a rewritten host. The
    # two cache-buster keys (CLAUDE_CODE_ATTRIBUTION_HEADER,
    # CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS) disable the per-request prompt
    # mutators that would otherwise re-prefill a local backend's KV cache on
    # every tool call; they exist only in the local env block, so assert they
    # reach the guest — the unit test pins only the in-process map shape.
    local settings
    if settings=$(lm_exec cat ./.claude/settings.json); then
        if echo "$settings" | grep -q "$claude_model" \
            && echo "$settings" | grep -q "ANTHROPIC_BASE_URL" \
            && echo "$settings" | grep -q "CLAUDE_CODE_ATTRIBUTION_HEADER" \
            && echo "$settings" | grep -q "CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS" \
            && ! echo "$settings" | grep -q "localhost"; then
            pass "claude settings.json has rewritten local env block"
        else
            fail "claude settings.json has rewritten local env block" "got: $settings"
        fi
    else
        fail "claude settings.json has rewritten local env block" \
            "cat failed; stderr: $(guest_stderr)"
    fi

    # Codex config.toml carries the provider block with a rewritten host.
    local codex_cfg
    if codex_cfg=$(lm_exec cat ./.codex/config.toml); then
        if echo "$codex_cfg" | grep -q "coop_local" \
            && echo "$codex_cfg" | grep -q "responses" \
            && echo "$codex_cfg" | grep -q "$codex_model" \
            && ! echo "$codex_cfg" | grep -q "localhost"; then
            pass "codex config.toml has rewritten local provider block"
        else
            fail "codex config.toml has rewritten local provider block" "got: $codex_cfg"
        fi
    else
        fail "codex config.toml has rewritten local provider block" \
            "cat failed; stderr: $(guest_stderr)"
    fi

    # Status now reports local with the model.
    if lm model "$inst_name" && echo "$HARNESS_OUT" | grep -qi "Mode:.*local" \
        && echo "$HARNESS_OUT" | grep -q "$claude_model"; then
        pass "model status reports local with endpoint"
    else
        fail "model status reports local with endpoint" "out: $HARNESS_OUT"
    fi

    # The selection must survive a stop/start: boot-time bootstrap re-applies
    # the persisted local mode.
    lm stop "$inst_name" >/dev/null 2>&1 || true
    if lm start "$inst_name" >/dev/null 2>&1; then
        if settings=$(lm_exec cat ./.claude/settings.json) \
            && echo "$settings" | grep -q "ANTHROPIC_BASE_URL"; then
            pass "local mode persists across stop/start"
        else
            fail "local mode persists across stop/start" "got: $settings"
        fi
    else
        fail "local mode persists across stop/start" "restart failed: $HARNESS_ERR"
    fi

    # Switch back to remote — both materializations must be dropped.
    if lm model "$inst_name" remote; then
        pass "model remote exits 0"
    else
        fail "model remote exits 0" "exit: $? stderr: $HARNESS_ERR"
    fi

    if settings=$(lm_exec cat ./.claude/settings.json) \
        && ! echo "$settings" | grep -q "ANTHROPIC_BASE_URL"; then
        pass "remote drops claude env block"
    else
        fail "remote drops claude env block" "got: $settings"
    fi

    if codex_cfg=$(lm_exec cat ./.codex/config.toml 2>/dev/null) \
        && echo "$codex_cfg" | grep -q "coop_local"; then
        fail "remote drops codex provider block" "stale provider: $codex_cfg"
    else
        pass "remote drops codex provider block"
    fi

    lm stop "$inst_name" 2>/dev/null || true
    lm destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    rm -r "$lm_dir"
}

# ── Credential-injecting proxy test (issue #411, --full only) ─────────
#
# Brings a VM up in proxy mode (remote model mode + `[proxy.*]` configured) and
# asserts the non-exposure property end-to-end on both backends. There is no
# mock upstream: the proxy pins TLS to the real hosts (a security property), so
# a local mock cannot present a trusted cert. Instead the checks are hermetic
# and need no upstream — the injection-into-the-header logic and capability
# gate are covered by the `coop-proxy` unit tests. Here we assert what only a
# live VM can:
#   - the guest is wired at the proxy (Codex `config.toml`, Claude
#     `settings.json`) and holds only the capability token;
#   - the raw keys are suppressed even when set on the host (crown jewel), and
#     Codex's `auth.json` is not staged;
#   - the proxy is reachable on host loopback and enforces the capability gate;
#   - `stop` tears the proxy down (the host port stops answering).
seatbelt_profile_path() {
    local script_dir="$1" binary="$2"
    if [[ -f "$script_dir/src/Cargo.toml" && -f "$script_dir/src/src/seatbelt-proxy.sb" ]]; then
        printf '%s\n' "$script_dir/src/src/seatbelt-proxy.sb"
        return 0
    fi
    if [[ -f "$script_dir/../Cargo.toml" && -f "$script_dir/../src/seatbelt-proxy.sb" ]]; then
        printf '%s\n' "$script_dir/../src/seatbelt-proxy.sb"
        return 0
    fi
    if [[ -f "$(dirname "$binary")/seatbelt-proxy.sb" ]]; then
        printf '%s\n' "$(dirname "$binary")/seatbelt-proxy.sb"
        return 0
    fi
    return 1
}

test_proxy() {
    echo ""
    echo "=== Phase: credential-injecting proxy (--full) ==="

    if ! command -v curl >/dev/null 2>&1; then
        if [[ "${COOP_TEST_REQUIRE_PROXY:-0}" == 1 ]]; then
            fail "credential-proxy prerequisites" "curl not available on host"
        else
            skip "credential-proxy test (curl not available on host)"
        fi
        return
    fi
    # The proxy needs the `coop-proxy` binary next to `coop`. It is not a
    # default workspace member (it needs cmake for aws-lc-rs), so a plain
    # `cargo build` / older deploy may not have it. Developer runs may skip;
    # required release runs fail before attempting `up`.
    if [[ ! -x "$(dirname "$BINARY")/coop-proxy" ]]; then
        if [[ "${COOP_TEST_REQUIRE_PROXY:-0}" == 1 ]]; then
            fail "credential-proxy prerequisites" "coop-proxy not built alongside coop"
        else
            skip "credential-proxy test (coop-proxy not built alongside coop)"
        fi
        return
    fi

    local inst_name="${INSTANCE}-proxy"
    local px_dir
    px_dir=$(mktemp -d)
    local cfg_file="$px_dir/config.toml"
    # Literal fake credentials: `resolve_cmd_value` returns a non-`cmd:` value
    # verbatim, so the proxy injects these. The test asserts they never reach
    # the guest — bootstrap never runs the agents, so a fake key is harmless.
    local openai_secret="sk-coop-it-openai-FAKE-do-not-use"
    local anthropic_secret="sk-ant-coop-it-FAKE-do-not-use"

    cat >"$cfg_file" <<CFGEOF
[claude]
github = "off"

[vm]
firecracker_control = "vsock"

[proxy.anthropic]
credential = "$anthropic_secret"
auth = "bearer"

[proxy.openai]
credential = "$openai_secret"
auth = "bearer"
CFGEOF

    # Unlike the model-test helpers, DO set host OPENAI_API_KEY/ANTHROPIC_API_KEY
    # (sentinels) so the test proves proxy mode SUPPRESSES them rather than
    # merely that they were absent.
    local host_openai="sk-host-openai-sentinel-LEAK"
    local host_anthropic="sk-ant-host-sentinel-LEAK"
    px() {
        local rc=0
        HARNESS_OUT=$(env -u GITHUB_TOKEN \
            OPENAI_API_KEY="$host_openai" ANTHROPIC_API_KEY="$host_anthropic" \
            "$BINARY" --config "$cfg_file" "$@" 2>"$tmpdir/stderr") || rc=$?
        HARNESS_ERR=$(cat "$tmpdir/stderr")
        return $rc
    }
    px_exec() {
        RUST_LOG=off env -u GITHUB_TOKEN \
            OPENAI_API_KEY="$host_openai" ANTHROPIC_API_KEY="$host_anthropic" \
            "$BINARY" --config "$cfg_file" exec "$inst_name" -- "$@" \
            2>"$tmpdir/guest_stderr"
    }

    local px_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$px_ws"
    # Proxy mode is wired during AGENT bootstrap, so this must NOT be --no-agents.
    if px up "$px_ws" --name "$inst_name"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up in proxy mode exits 0"
    else
        fail "up in proxy mode exits 0" "exit: $? stderr: $HARNESS_ERR"
        rm -r "$px_dir"
        return
    fi

    # A directory at the credential path makes rm -f fail even for guest root.
    # Proxy startup must refuse to continue.
    if px_exec mkdir ./.codex/auth.json && px stop "$inst_name"; then
        if px start "$inst_name"; then
            fail "proxy restart fails closed when auth cleanup fails" "start unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"Failed to remove stale guest ~/.codex/auth.json"* ]]; then
            pass "proxy restart fails closed when auth cleanup fails"
        else
            fail "proxy restart fails closed when auth cleanup fails" "unexpected failure: $HARNESS_ERR"
        fi
        # Start without bootstrap to remove the deliberate obstruction, then
        # the normal restart below tests successful stale-file cleanup.
        px stop "$inst_name" || true
        if ! px start "$inst_name" --no-agents \
            || ! px_exec rmdir ./.codex/auth.json; then
            fail "recover proxy VM after auth cleanup refusal" "stderr: $HARNESS_ERR"
        fi
    else
        fail "prepare auth cleanup refusal" "stderr: $HARNESS_ERR"
    fi

    # Existing direct-auth VMs (and committed images) can already contain this
    # file. Excluding it from the host copy alone does not remove guest state.
    if px_exec sh -c 'mkdir -p ~/.codex && printf stale > ~/.codex/auth.json' \
        && px_exec test -f ./.codex/auth.json; then
        pass "seed stale Codex auth.json before proxy restart"
    else
        fail "seed stale Codex auth.json before proxy restart" "stderr: $(guest_stderr)"
    fi
    if px stop "$inst_name" && px start "$inst_name"; then
        pass "restart proxy VM with stale direct credentials exits 0"
    else
        fail "restart proxy VM with stale direct credentials exits 0" "stderr: $HARNESS_ERR"
    fi

    # Pin the user-facing status contract against the same running instance.
    # Literal credentials are deliberately used above, so this also proves the
    # command redacts them rather than leaking either value to stdout.
    if px proxy status --vm "$inst_name"; then
        if echo "$HARNESS_OUT" | grep -q 'anthropic.*default.*bearer.*redacted' \
            && echo "$HARNESS_OUT" | grep -q 'openai.*default.*bearer.*redacted' \
            && ! echo "$HARNESS_OUT" | grep -qF "$anthropic_secret" \
            && ! echo "$HARNESS_OUT" | grep -qF "$openai_secret"; then
            pass "proxy status shows redacted provider defaults"
        else
            fail "proxy status shows redacted provider defaults" "out: $HARNESS_OUT"
        fi
    else
        fail "proxy status --vm exits 0" "stderr: $HARNESS_ERR"
    fi

    # Exercise the persisted per-VM representation used by `proxy setup --vm`.
    # The wizard itself is intentionally interactive; seeding proxy.json keeps
    # the suite noninteractive while testing load, precedence, status, and
    # redaction through the public command.
    local override_secret="sk-ant-coop-it-override-FAKE-do-not-use"
    local proxy_state="$HOME/.coop/instances/$inst_name/proxy.json"
    cat >"$proxy_state" <<STATEEOF
{
  "anthropic": {
    "credential": "$override_secret",
    "auth": "api_key"
  }
}
STATEEOF
    chmod 600 "$proxy_state"
    if px proxy status --vm "$inst_name"; then
        if echo "$HARNESS_OUT" | grep -q 'anthropic.*override.*api_key.*redacted' \
            && echo "$HARNESS_OUT" | grep -q 'openai.*default.*bearer.*redacted' \
            && ! echo "$HARNESS_OUT" | grep -qF "$override_secret"; then
            pass "proxy status resolves and redacts a per-VM override"
        else
            fail "proxy status resolves and redacts a per-VM override" "out: $HARNESS_OUT"
        fi
    else
        fail "proxy status reads a per-VM override" "stderr: $HARNESS_ERR"
    fi

    # ── Codex (OpenAI) guest wiring ──
    local codex_cfg
    if codex_cfg=$(px_exec cat ./.codex/config.toml); then
        if echo "$codex_cfg" | grep -q "coop_local" \
            && echo "$codex_cfg" | grep -q "responses" \
            && echo "$codex_cfg" | grep -Eq "127\.0\.0\.1:[0-9]+/v1" \
            && echo "$codex_cfg" | grep -q "COOP_LOCAL_API_KEY"; then
            pass "codex config.toml points at the proxy (coop_local, responses, /v1)"
        else
            fail "codex config.toml points at the proxy" "got: $codex_cfg"
        fi
        if echo "$codex_cfg" | grep -q "$openai_secret"; then
            fail "openai credential absent from codex config" "leaked into config.toml"
        else
            pass "openai credential absent from codex config"
        fi
    else
        fail "codex config.toml readable" "cat failed; stderr: $(guest_stderr)"
    fi

    # The seeded auth.json must be actively removed, not only excluded from staging.
    if px_exec test ! -e ./.codex/auth.json; then
        pass "codex proxy restart removes stale auth.json"
    else
        fail "codex proxy restart removes stale auth.json" "auth.json remains or guest check failed: $(guest_stderr)"
    fi

    # ── Crown jewel: raw keys never enter the guest env ──
    local guest_env
    guest_env=$(px_exec env || true)
    if echo "$guest_env" | grep -q "^COOP_LOCAL_API_KEY="; then
        pass "guest holds the capability token (COOP_LOCAL_API_KEY)"
    else
        fail "guest holds the capability token" "COOP_LOCAL_API_KEY not in guest env"
    fi
    if echo "$guest_env" | grep -q "^OPENAI_API_KEY="; then
        fail "OPENAI_API_KEY suppressed in guest (proxy mode)" "it was forwarded"
    elif echo "$guest_env" | grep -qF "$openai_secret" \
        || echo "$guest_env" | grep -qF "$host_openai"; then
        fail "raw OpenAI key absent from guest env" "a raw key value leaked"
    else
        pass "raw OpenAI key suppressed and absent from guest env"
    fi
    if echo "$guest_env" | grep -q "^ANTHROPIC_API_KEY="; then
        fail "ANTHROPIC_API_KEY suppressed in guest (proxy mode)" "it was forwarded"
    else
        pass "ANTHROPIC_API_KEY suppressed in guest"
    fi

    # ── Claude (Anthropic) guest wiring ──
    local settings
    if settings=$(px_exec cat ./.claude/settings.json); then
        if echo "$settings" | grep -q "ANTHROPIC_BASE_URL" \
            && echo "$settings" | grep -q "ANTHROPIC_AUTH_TOKEN" \
            && ! echo "$settings" | grep -q "$anthropic_secret"; then
            pass "claude settings.json points at the proxy with the capability token"
        else
            fail "claude settings.json points at the proxy" "got: $settings"
        fi
    else
        fail "claude settings.json readable" "cat failed; stderr: $(guest_stderr)"
    fi

    # ── The proxy is reachable on host loopback and enforces the gate ──
    # The proxy binds 127.0.0.1:<port> on the host and is reverse-tunnelled into
    # the guest, so the host exercises the same listener. A request without the
    # token is refused locally with 401. With the token, an allowlisted
    # operation reaches the real host, yielding 502 with no egress or an
    # upstream auth error. Status alone is ambiguous because upstream auth can
    # also return 401/403, so the fixed local bodies identify gate refusals.
    local oai_port cap_token
    oai_port=$(echo "$codex_cfg" | grep -oE '127\.0\.0\.1:[0-9]+' | head -1 | cut -d: -f2 || true)
    cap_token=$(echo "$guest_env" | grep '^COOP_LOCAL_API_KEY=' | cut -d= -f2- || true)
    if [[ -n "$oai_port" ]]; then
        local no_tok tok no_tok_status tok_status response_body
        local no_tok_body_file="$tmpdir/proxy-no-token-body"
        local tok_body_file="$tmpdir/proxy-token-body"
        response_body='{"model":"gpt-4.1","input":"ping"}'
        no_tok_status=$(curl -s --max-time 10 -X POST \
            "http://127.0.0.1:$oai_port/v1/responses" \
            -H "Content-Type: application/json" --data "$response_body" \
            --output "$no_tok_body_file" --write-out '%{http_code}' || true)
        no_tok=$(cat "$no_tok_body_file" 2>/dev/null || true)
        tok_status=$(curl -s --max-time 15 -X POST \
            "http://127.0.0.1:$oai_port/v1/responses" \
            -H "Authorization: Bearer $cap_token" -H "Content-Type: application/json" \
            --data "$response_body" --output "$tok_body_file" \
            --write-out '%{http_code}' || true)
        tok=$(cat "$tok_body_file" 2>/dev/null || true)
        if [[ "$no_tok_status" == "401" ]] \
            && echo "$no_tok" | grep -Fqi "missing or invalid coop-proxy capability token"; then
            pass "openai proxy refuses a request missing the capability token"
        else
            fail "openai proxy refuses a request missing the capability token" \
                "status: $no_tok_status body: $no_tok"
        fi
        if echo "$tok" | grep -Fqi "missing or invalid coop-proxy capability token"; then
            fail "valid capability token forwards an allowed operation" \
                "local capability refusal (status $tok_status): $tok"
        elif echo "$tok" | grep -Fqi "operation is not allowed by coop-proxy"; then
            fail "valid capability token forwards an allowed operation" \
                "local operation-policy refusal (status $tok_status): $tok"
        elif [[ "$tok_status" =~ ^[1-5][0-9][0-9]$ ]]; then
            pass "valid capability token forwards an allowed operation"
        else
            fail "valid capability token forwards an allowed operation" \
                "no HTTP response (status: $tok_status body: $tok)"
        fi
    else
        fail "locate openai proxy port" "no 127.0.0.1:<port> in codex config"
    fi

    if [[ "$(uname -s)" == Linux ]]; then
        if px network "$inst_name" isolated --restart; then
            pass "proxy-backed VM transitions to structural isolated mode"
        else
            fail "proxy-backed VM transitions to structural isolated mode" \
                "stderr: $HARNESS_ERR"
        fi

        guest_env=$(px_exec env || true)
        codex_cfg=$(px_exec cat ./.codex/config.toml || true)
        settings=$(px_exec cat ./.claude/settings.json || true)
        oai_port=$(echo "$codex_cfg" | grep -oE '127\.0\.0\.1:[0-9]+' | head -1 | cut -d: -f2 || true)
        cap_token=$(echo "$guest_env" | grep '^COOP_LOCAL_API_KEY=' | cut -d= -f2- || true)
        local anthropic_port anthropic_token
        anthropic_port=$(python3 -c 'import json,sys,urllib.parse; print(urllib.parse.urlparse(json.load(sys.stdin)["env"]["ANTHROPIC_BASE_URL"]).port)' <<<"$settings")
        anthropic_token=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["env"]["ANTHROPIC_AUTH_TOKEN"])' <<<"$settings")
        if ! echo "$guest_env" | grep -Eq \
            '^(OPENAI_API_KEY|ANTHROPIC_API_KEY|CLAUDE_CODE_OAUTH_TOKEN|ANTHROPIC_AUTH_TOKEN)=' \
            && px_exec sh -c \
                '! ip route show default | grep -q . && ! getent hosts example.com >/dev/null 2>&1'; then
            pass "isolated proxy boot has no raw provider credential or general route"
        else
            fail "isolated proxy boot has no raw provider credential or general route" \
                "guest env or route violated isolation"
        fi

        local guest_proxy_status guest_proxy_body
        guest_proxy_status=$(px_exec curl -sS --max-time 15 -X POST \
            "http://127.0.0.1:$oai_port/v1/responses" \
            -H "Authorization: Bearer $cap_token" -H "Content-Type: application/json" \
            --data '{"model":"gpt-4.1","input":"isolated-ping"}' \
            --output /tmp/isolated-proxy-body --write-out '%{http_code}' || true)
        guest_proxy_body=$(px_exec cat /tmp/isolated-proxy-body 2>/dev/null || true)
        if [[ "$guest_proxy_status" == "401" ]] \
            && echo "$guest_proxy_body" | grep -Fqi 'invalid_api_key' \
            && ! echo "$guest_proxy_body" | grep -Fqi \
                'missing or invalid coop-proxy capability token' \
            && ! echo "$guest_proxy_body" | grep -Fqi \
                'operation is not allowed by coop-proxy'; then
            pass "isolated guest reaches OpenAI only through the managed reverse proxy"
        else
            fail "isolated guest reaches OpenAI only through the managed reverse proxy" \
                "status=$guest_proxy_status body=$guest_proxy_body"
        fi

        local anthropic_status anthropic_body
        anthropic_status=$(px_exec curl -sS --max-time 15 -X POST \
            "http://127.0.0.1:$anthropic_port/v1/messages" \
            -H "x-api-key: $anthropic_token" -H "anthropic-version: 2023-06-01" \
            -H "Content-Type: application/json" \
            --data '{"model":"claude-sonnet-4-5","max_tokens":1,"messages":[{"role":"user","content":"isolated-ping"}]}' \
            --output /tmp/isolated-anthropic-body --write-out '%{http_code}' || true)
        anthropic_body=$(px_exec cat /tmp/isolated-anthropic-body 2>/dev/null || true)
        if [[ "$anthropic_status" == "401" ]] \
            && echo "$anthropic_body" | grep -Fqi 'authentication_error' \
            && ! echo "$anthropic_body" | grep -Fqi \
                'missing or invalid coop-proxy capability token' \
            && ! echo "$anthropic_body" | grep -Fqi \
                'operation is not allowed by coop-proxy'; then
            pass "isolated guest reaches Anthropic only through the managed reverse proxy"
        else
            fail "isolated guest reaches Anthropic only through the managed reverse proxy" \
                "status=$anthropic_status body=$anthropic_body"
        fi

        if px grok "$inst_name" -- --version; then
            fail "isolated Grok launch fails locally" "launch unexpectedly succeeded"
        elif [[ "$HARNESS_ERR" == *"Grok Build is unsupported in isolated network mode"* ]]; then
            pass "isolated Grok launch fails locally"
        else
            fail "isolated Grok launch fails locally" "stderr: $HARNESS_ERR"
        fi

        local openai_token_file="$HOME/.coop/instances/$inst_name/proxy-openai.token"
        if mv "$openai_token_file" "$openai_token_file.missing" \
            && ! px codex "$inst_name" -- --version \
            && [[ "$HARNESS_ERR" == *"capability token is missing or empty"* ]]; then
            pass "isolated Codex launch fails locally when its capability token is missing"
        else
            fail "isolated Codex launch fails locally when its capability token is missing" \
                "stderr: $HARNESS_ERR"
        fi
        mv "$openai_token_file.missing" "$openai_token_file" 2>/dev/null || true

        local openai_tunnel_pid="$HOME/.coop/instances/$inst_name/proxy-openai-fwd.pid"
        local tunnel_terminated=0
        if python3 - "$openai_tunnel_pid" <<'PY'
import json
import os
from pathlib import Path
import signal
import sys

record = json.loads(Path(sys.argv[1]).read_text())
pid = record["pid"]
with os.fdopen(os.pidfd_open(pid)) as pidfd:
    stat = Path(f"/proc/{pid}/stat").read_text()
    start_identity = int(stat.rsplit(") ", 1)[1].split()[19])
    if start_identity != record["start_identity"]:
        sys.exit("proxy tunnel PID no longer names the recorded process")
    signal.pidfd_send_signal(pidfd.fileno(), signal.SIGTERM)
PY
        then
            tunnel_terminated=1
        fi
        if [[ $tunnel_terminated -eq 1 ]] && sleep 1 \
            && ! px codex "$inst_name" -- --version \
            && [[ "$HARNESS_ERR" == *"proxy is unavailable in isolated network mode"* ]]; then
            pass "isolated Codex launch fails locally after its tunnel terminates"
        else
            fail "isolated Codex launch fails locally after its tunnel terminates" \
                "stderr: $HARNESS_ERR"
        fi
    fi

    # ── The jail confines the host-side proxy (issue #411, slice 3) ──
    # Prove the confinement coop applies to `coop-proxy` actually restricts on
    # this host: a filesystem write, a program exec, and egress to a
    # non-upstream port are all blocked, while the upstream port (:443) stays
    # reachable. `coop-proxy --jail-selftest` runs the identical probe under
    # whichever mechanism confined it — Linux self-applies Landlock; macOS
    # applies the same Seatbelt profile coop uses, via `sandbox-exec` — and
    # exits 0 with "=> PASS" only if all four hold. This is the host-side
    # analog of the guest-side non-exposure checks above.
    local proxy_bin selftest_out selftest_rc=0
    proxy_bin="$(dirname "$BINARY")/coop-proxy"
    if [[ "$(uname -s)" == "Darwin" ]]; then
        local sb_profile
        if sb_profile=$(seatbelt_profile_path "$(dirname "${BASH_SOURCE[0]}")" "$BINARY"); then
            # Pass the profile inline with -p (as coop's launcher does), not -f,
            # and bind PROXY_BIN to the proxy's absolute path (as the launcher
            # does), so the smoke test exercises the same code path production
            # uses. `pwd -P` resolves the dir the way the kernel does at exec.
            local proxy_bin_abs
            proxy_bin_abs="$(cd "$(dirname "$proxy_bin")" && pwd -P)/$(basename "$proxy_bin")"
            selftest_out=$(sandbox-exec -D "PROXY_BIN=$proxy_bin_abs" \
                -p "$(cat "$sb_profile")" "$proxy_bin_abs" --jail-selftest 2>&1) \
                || selftest_rc=$?
            if [[ $selftest_rc -eq 0 ]] && echo "$selftest_out" | grep -q "=> PASS"; then
                pass "proxy jail confines coop-proxy (Seatbelt: no fs-write/exec/off-list egress)"
            else
                fail "proxy jail confines coop-proxy (Seatbelt)" "rc=$selftest_rc out: $selftest_out"
            fi
        else
            if [[ "${COOP_TEST_REQUIRE_PROXY:-0}" == 1 ]]; then
                fail "proxy jail self-test" "Seatbelt profile not found beside source or binary"
            else
                skip "proxy jail self-test (Seatbelt profile not found beside source or binary)"
            fi
        fi
    else
        selftest_out=$("$proxy_bin" --jail-selftest 2>&1) || selftest_rc=$?
        if [[ $selftest_rc -eq 0 ]] && echo "$selftest_out" | grep -q "=> PASS"; then
            pass "proxy jail confines coop-proxy (Landlock: no fs-write/exec/off-list egress)"
        else
            fail "proxy jail confines coop-proxy (Landlock)" "rc=$selftest_rc out: $selftest_out"
        fi
    fi

    # ── Teardown tears the proxy down ──
    px stop "$inst_name" >/dev/null 2>&1 || true
    if [[ -n "$oai_port" ]]; then
        if curl -s --max-time 3 -o /dev/null "http://127.0.0.1:$oai_port/v1/models"; then
            fail "stop tears the proxy down" "proxy still answering on 127.0.0.1:$oai_port"
        else
            pass "stop tears the proxy down (host port no longer answers)"
        fi
    fi

    px destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    rm -r "$px_dir"
    proxy_phase_ran=1
}

# ── Interrupted setup test (--full only) ──────────────────────

setup_session_live_count() {
    ps -eo sid=,stat= | awk -v sid="$1" \
        '$1 == sid && $2 !~ /^Z/ { count++ } END { print count + 0 }'
}

setup_chroot_child_live() {
    local sid=$1 mount_path=$2 pid root

    # The mount appears before setup launches chroot. Require a process whose
    # actual root is that mount, not just another setup tool in the session.
    while IFS= read -r pid; do
        root=$(sudo -n readlink -- "/proc/$pid/root" 2>/dev/null) || continue
        [[ $root == "$mount_path" ]] && return 0
    done < <(ps -eo sid=,pid=,stat= | awk -v sid="$sid" \
        '$1 == sid && $3 !~ /^Z/ { print $2 }')
    return 1
}

stop_interrupted_setup_session() {
    local sid=$1 remaining

    [[ $sid =~ ^[1-9][0-9]*$ ]] || return 1

    # setup's bounded subprocesses use separate process groups. A dedicated
    # session lets the fixture stop every child left after SIGKILLing setup.
    sudo -n pkill -TERM -s "$sid" 2>/dev/null || true
    for _ in {1..5}; do
        remaining=$(setup_session_live_count "$sid") || {
            echo "  Could not inspect interrupted setup session" >&2
            return 1
        }
        [[ $remaining -eq 0 ]] && return 0
        sleep 1
    done
    sudo -n pkill -KILL -s "$sid" 2>/dev/null || true
    for _ in {1..10}; do
        remaining=$(setup_session_live_count "$sid") || {
            echo "  Could not inspect interrupted setup session" >&2
            return 1
        }
        [[ $remaining -eq 0 ]] && return 0
        sleep 1
    done
    echo "  Interrupted setup session still has $remaining live process(es)" >&2
    return 1
}

test_interrupted_setup() {
    echo ""
    echo "=== Phase: interrupted setup recovery ==="

    # Use a separate named image so we don't risk the default image
    local img="interrupted-$$"
    local mount_path="$HOME/.coop/rootfs-mount"

    # Linux setup tools use separate process groups. Keep them in one session
    # so the fixture can end descendants after crashing the setup parent.
    local linux_session=0
    local session_file="$tmpdir/int-session"
    if [[ $(uname -s) == Linux ]]; then
        linux_session=1
        local required_tool
        for required_tool in python3 ps pkill awk mountpoint readlink; do
            if ! command -v "$required_tool" >/dev/null 2>&1; then
                fail "interrupted setup prerequisites" "missing $required_tool"
                return
            fi
        done
        if mountpoint -q "$mount_path"; then
            fail "interrupted setup starts with unmounted rootfs" "mount already active"
            return
        fi
        # setsid(1) can fork when its caller is a process-group leader. Python
        # calls setsid(2), records its own PID only after success, and execs
        # in place; $! stays the setup PID and wait can prove SIGKILL occurred.
        python3 -c '
import os
import sys
os.setsid()
with open(sys.argv[1], "x", encoding="ascii") as session_file:
    session_file.write(f"{os.getpid()}\n")
os.execvp(sys.argv[2], sys.argv[2:])
' "$session_file" "$BINARY" setup -y --image "$img" --profile python,node \
            >"$tmpdir/int-stdout" 2>"$tmpdir/int-stderr" &
    else
        "$BINARY" setup -y --image "$img" --profile python,node \
            >"$tmpdir/int-stdout" 2>"$tmpdir/int-stderr" &
    fi
    local setup_pid=$!
    local setup_sid=""

    if [[ $linux_session -eq 1 ]]; then
        # The launcher writes this private handoff only after setsid(2)
        # succeeds. It remains available even if setup exits immediately.
        for _ in {1..20}; do
            if [[ -s $session_file ]]; then
                IFS= read -r setup_sid < "$session_file" || true
                break
            fi
            sleep 0.1
        done
        if [[ $setup_sid != "$setup_pid" ]]; then
            kill -9 "$setup_pid" 2>/dev/null || true
            wait "$setup_pid" 2>/dev/null || true
            fail "interrupted setup isolated session" "leader PID and session ID differ"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
    fi

    # On Linux, interrupt while the template mount is active. The old broad
    # log marker could fire during download, before recovery had any mount to
    # clean up. The Lima path retains its existing build marker.
    local waited=0
    local wait_limit=90
    [[ $linux_session -eq 1 ]] && wait_limit=240
    while [[ $waited -lt $wait_limit ]]; do
        # Check if process already exited (build finished before we could kill)
        if ! kill -0 "$setup_pid" 2>/dev/null \
                || [[ $(ps -o stat= -p "$setup_pid" 2>/dev/null) == Z* ]]; then
            break
        fi
        if [[ $linux_session -eq 1 ]] \
                && mountpoint -q "$mount_path" \
                && setup_chroot_child_live "$setup_sid" "$mount_path"; then
            break
        fi
        if [[ $linux_session -eq 0 ]] \
                && grep -qi "building\|installing\|Starting builder\|downloading" \
                    "$tmpdir/int-stderr" 2>/dev/null; then
            break
        fi
        sleep 1
        waited=$((waited + 1))
    done

    if ! kill -0 "$setup_pid" 2>/dev/null \
            || [[ $(ps -o stat= -p "$setup_pid" 2>/dev/null) == Z* ]]; then
        # A completed build cannot be interrupted; an early error is a test
        # failure, not a reason to skip the recovery check.
        local setup_rc=0
        wait "$setup_pid" 2>/dev/null || setup_rc=$?
        if [[ $linux_session -eq 1 ]] \
                && ! stop_interrupted_setup_session "$setup_sid"; then
            fail "interrupted setup fixture stopped" "live descendants remain"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
        if [[ $linux_session -eq 1 ]]; then
            fail "interrupted setup reached build" "setup exited before interruption (status $setup_rc)"
            echo "  Retaining interrupted setup image $img for inspection" >&2
        elif [[ $setup_rc -eq 0 ]]; then
            skip "interrupted setup" "build completed before kill"
        else
            fail "interrupted setup reached build" "setup exited before interruption"
        fi
        [[ $linux_session -eq 0 ]] && coop images --delete "$img" 2>/dev/null || true
        return
    fi

    if [[ $linux_session -eq 1 ]] \
            && { ! mountpoint -q "$mount_path" \
                || [[ ! -f "$HOME/.coop/images/$img/rootfs-template.ext4.new" ]] \
                || ! setup_chroot_child_live "$setup_sid" "$mount_path"; }; then
        kill -9 "$setup_pid" 2>/dev/null || true
        wait "$setup_pid" 2>/dev/null || true
        if ! stop_interrupted_setup_session "$setup_sid"; then
            fail "interrupted setup fixture stopped" "live descendants remain"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
        fail "interrupted setup reached its chroot child" "no live chroot child after ${waited}s"
        echo "  Retaining interrupted setup image $img for inspection" >&2
        return
    fi
    [[ $linux_session -eq 1 ]] && pass "interrupted setup entered chroot"

    # Let it get deeper into the build
    [[ $linux_session -eq 0 ]] && sleep 5

    # SIGKILL — bypasses signal handlers, simulates a crash. Require the
    # signal exit status so a process that finished during the race cannot
    # make this recovery check pass without an actual interruption.
    local kill_rc=0 wait_rc=0
    kill -9 "$setup_pid" 2>/dev/null || kill_rc=$?
    wait "$setup_pid" 2>/dev/null || wait_rc=$?
    if [[ $kill_rc -ne 0 || $wait_rc -ne 137 ]]; then
        if [[ $linux_session -eq 1 ]] \
                && ! stop_interrupted_setup_session "$setup_sid"; then
            fail "interrupted setup fixture stopped" "live descendants remain"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
        fail "setup killed mid-build (SIGKILL)" "signal rc=$kill_rc, wait status=$wait_rc"
        if [[ $linux_session -eq 1 ]]; then
            echo "  Retaining interrupted setup image $img for inspection" >&2
        else
            coop images --delete "$img" 2>/dev/null || true
        fi
        return
    fi
    pass "setup killed mid-build (SIGKILL)"

    if [[ $linux_session -eq 1 ]]; then
        if ! setup_chroot_child_live "$setup_sid" "$mount_path"; then
            if ! stop_interrupted_setup_session "$setup_sid"; then
                fail "interrupted setup fixture stopped" "live descendants remain"
            fi
            fail "interrupted setup left an orphaned chroot child" "none remained after SIGKILL"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
        pass "interrupted setup left an orphaned chroot child"

        # The parent died without running MountGuard. End the fixture's
        # orphaned chroot work before checking recovery; a live child can
        # legitimately keep the mount busy beyond recovery's 90s deadline.
        if ! stop_interrupted_setup_session "$setup_sid"; then
            fail "interrupted setup fixture stopped" "live descendants remain"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
        # Recovery must see the mount left by the crash. This trips if the
        # fixture was killed before mounting or cleanup already removed it.
        if mountpoint -q "$mount_path"; then
            pass "interrupted rootfs remains mounted for recovery"
        else
            fail "interrupted rootfs remains mounted for recovery" "mount absent"
            echo "  Retaining interrupted setup image $img for inspection" >&2
            return
        fi
    fi

    # Retry — setup should clean up leftover state and succeed
    if coop setup -y --image "$img" --profile python,node; then
        pass "setup succeeds after interrupted build"
    else
        fail "setup succeeds after interrupted build" "exit code: $?"
        echo "stderr: $HARNESS_ERR"
        if [[ $linux_session -eq 1 ]]; then
            local mount_state=unmounted
            mountpoint -q "$mount_path" && mount_state=mounted
            echo "recovery diagnostics: rootfs=$mount_state, fixture session live=$(setup_session_live_count "$setup_sid")"
        fi
        if [[ $linux_session -eq 1 ]]; then
            echo "  Retaining interrupted setup image $img for inspection" >&2
        else
            coop images --delete "$img" 2>/dev/null || true
        fi
        return
    fi

    # Verify the image works: start a VM and check basic connectivity
    local inst_name="${INSTANCE}-recovery"
    local recovery_ws="$tmpdir/${inst_name}-ws"
    mkdir -p "$recovery_ws"
    if coop up "$recovery_ws" --name "$inst_name" --no-agents --image "$img"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up from recovered image exits 0"
    else
        fail "up from recovered image exits 0" "exit code: $?"
        coop images --delete "$img" 2>/dev/null || true
        return
    fi

    GUEST_INSTANCE="$inst_name"
    local reply
    if reply=$(guest_exec echo ok) && [[ "$reply" == *ok* ]]; then
        pass "guest SSH works after recovery"
    else
        fail "guest SSH works after recovery" "reply: '$reply'"
    fi
    unset GUEST_INSTANCE

    # Clean up
    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    coop images --delete "$img" 2>/dev/null || true
}

# ── Creation hooks (--full only) ───────────────────────────────

prepare_creation_hooks_fixture() {
    local source=$1 cfg=$2
    mkdir -p "$source"
    printf '%s\n' workspace-ready > "$source/creation-input"
    cat > "$cfg" <<'TOML'
github = "off"
post_create = '''
test "$PATH" = /coop-creation-guest-only:/usr/local/bin:/usr/bin:/bin
test "$COOP_SSH_ENV_0" = creation-alias
test "$(cat /workspace/creation-input)" = workspace-ready
printf 'global:%s:%s\n' "$PWD" "$CREATION_TEST" >> /home/ubuntu/.creation-log
test -f "$HOME/global-ready"
'''
post_start = "echo saved-post-start >> /home/ubuntu/.creation-log"
TOML
}

# shellcheck disable=SC2016 # Guest shells must expand these expressions, not the host.
test_creation_hooks() {
    echo ""
    echo "=== Phase: creation hook failure and retry ==="
    local inst_name="${INSTANCE}-creation"
    local source="$tmpdir/creation-workspace" cfg="$tmpdir/creation.toml"
    prepare_creation_hooks_fixture "$source" "$cfg"
    STARTED_INSTANCES+=("$inst_name")
    if coop_fails --config "$cfg" up "$source" --name "$inst_name" --no-agents \
        --env CREATION_TEST=from-cli --env COOP_SSH_ENV_0=creation-alias \
        --env PATH=/coop-creation-guest-only:/usr/local/bin:/usr/bin:/bin &&
        [[ "$HARNESS_ERR" == *"global post_create failed"* ]]; then
        pass "global creation failure retains the VM"
    else
        fail "global creation failure retains the VM" "$HARNESS_ERR"
        return
    fi
    GUEST_INSTANCE="$inst_name"
    if guest_exec bash -c 'test "$(cat /home/ubuntu/.creation-log)" = global:/home/ubuntu:from-cli' &&
        coop_fails --config "$cfg" codex "$inst_name" -- --version &&
        [[ "$HARNESS_ERR" == *"Creation setup is unfinished"* ]]; then
        pass "global failure blocks startup hooks and agent launch but allows debugging"
    else
        fail "global failure blocks startup hooks and agent launch but allows debugging"
    fi
    finish_creation_hooks_retry "$inst_name" "$source" "$cfg"
    test_creation_hooks_restore "$inst_name" "$source" "$cfg"
    unset GUEST_INSTANCE
    coop destroy "$inst_name"
    untrack_instance "$inst_name"
}

# shellcheck disable=SC2016 # Guest shells must expand these expressions, not the host.
finish_creation_hooks_retry() {
    local inst_name=$1 source=$2 cfg=$3
    guest_exec touch /home/ubuntu/global-ready
    cat > "$cfg" <<'TOML'
github = "off"
post_create = "exit 99"
post_start = "echo changed-post-start >> /home/ubuntu/.creation-log"
TOML
    if coop --config "$cfg" up "$source" &&
        guest_exec bash -c 'test "$(grep -c "^global:" /home/ubuntu/.creation-log)" = 2 &&
            test "$(tail -n 1 /home/ubuntu/.creation-log)" = saved-post-start &&
            test "$(wc -l < /home/ubuntu/.creation-log)" = 3'; then
        pass "retry keeps the global recipe and saved environment and runs saved post_start"
    else
        fail "retry keeps the global recipe and saved environment and runs saved post_start" "$HARNESS_ERR"
    fi
    coop --config "$cfg" up "$source"
    if guest_exec bash -c 'test "$(wc -l < /home/ubuntu/.creation-log)" = 3' &&
        coop --config "$cfg" codex "$inst_name" -- --version; then
        pass "completed setup permits agents and reconnect does not rerun hooks"
    else
        fail "completed setup permits agents and reconnect does not rerun hooks" "$HARNESS_ERR"
    fi
    coop stop "$inst_name"
    if coop --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        guest_exec bash -c 'test "$(wc -l < /home/ubuntu/.creation-log)" = 4 &&
            test "$(tail -n 1 /home/ubuntu/.creation-log)" = changed-post-start'; then
        pass "normal restart skips completed creation hook and runs current post_start"
    else
        fail "normal restart skips completed creation hook and runs current post_start" "$HARNESS_ERR"
    fi
}

test_creation_hooks_restore() {
    local inst_name=$1 source=$2 cfg=$3
    if coop_fails --config "$cfg" restore "$inst_name" --reprovision --no-agents -y &&
        [[ "$HARNESS_ERR" == *"global post_create failed"* ]] &&
        [[ "$HARNESS_ERR" != *"--reprovision"* ]] &&
        guest_exec test -f /workspace/creation-input; then
        pass "reprovision resets creation progress and copies workspace before retrying saved hooks"
    else
        fail "reprovision resets creation progress and copies workspace before retrying saved hooks" "$HARNESS_ERR"
    fi
    guest_exec touch /home/ubuntu/global-ready
    coop --config "$cfg" up "$source"
    coop stop "$inst_name"
    coop --config "$cfg" restore "$inst_name" --image default
    if coop_fails --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        [[ "$HARNESS_ERR" == *"global post_create failed"* ]]; then
        pass "plain restore invalidates completed creation hook"
    else
        fail "plain restore invalidates completed creation hook" "$HARNESS_ERR"
    fi
}

prepare_creation_restart_fixture() {
    local source=$1 cfg=$2
    mkdir -p "$source"
    echo old > "$source/payload"
    cat > "$cfg" <<TOML
github = "off"
post_create = '''
cat "\$HOME/.creation-payload" >> "\$HOME/.creation-attempts"
test -f "\$HOME/.creation-repaired"
'''
[[guest_files]]
source = "$source/payload"
destination = "~/.creation-payload"
TOML
}

# shellcheck disable=SC2016 # The wrapper and guest assertions expand inside the VM.
test_creation_restart_serialization() {
    echo ""
    echo "=== Phase: creation retry during restart provisioning ==="
    local inst_name="${INSTANCE}-restart-hooks"
    local source="$tmpdir/creation-restart" cfg="$tmpdir/creation-restart.toml"
    prepare_creation_restart_fixture "$source" "$cfg"
    STARTED_INSTANCES+=("$inst_name")
    GUEST_INSTANCE="$inst_name"
    if ! coop_fails --config "$cfg" up "$source" --name "$inst_name" \
        --no-agents; then
        fail "restart serialization fixture starts with a failed creation command"
        return
    fi
    guest_exec bash -c 'cat > /tmp/rsync-wrapper <<'"'"'SCRIPT'"'"'
#!/bin/bash
set -euo pipefail
if [[ $* == *coop-guest-files-* ]]; then
    test ! -e "$HOME/.creation-copy-fail" || exit 1
    touch "$HOME/.creation-copy-began"
    until test -e "$HOME/.creation-copy-release"; do sleep 0.1; done
fi
exec /usr/bin/rsync "$@"
SCRIPT
sudo install -m 755 /tmp/rsync-wrapper /usr/local/bin/rsync
touch "$HOME/.creation-copy-fail" "$HOME/.creation-repaired"'
    echo refreshed > "$source/payload"
    coop stop "$inst_name"
    if coop_fails --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        coop_fails --config "$cfg" up "$source" &&
        [[ "$HARNESS_ERR" == *"Boot prerequisites are unfinished"* ]]; then
        pass "running retries cannot bypass failed boot prerequisites"
    else
        fail "running retries cannot bypass failed boot prerequisites" "$HARNESS_ERR"
    fi
    guest_exec rm /home/ubuntu/.creation-copy-fail
    coop stop "$inst_name"
    check_creation_restart_serialization "$inst_name" "$source" "$cfg"
    unset GUEST_INSTANCE
    coop destroy "$inst_name"
    untrack_instance "$inst_name"
}

# shellcheck disable=SC2016 # Guest shells must expand these expressions, not the host.
check_creation_restart_serialization() {
    local inst_name=$1 source=$2 cfg=$3
    "$BINARY" --config "$cfg" start "$inst_name" --no-agents --no-prompt \
        > "$tmpdir/creation-restart.log" 2>&1 &
    local first=$!
    local attempt
    for ((attempt = 0; attempt < 90; attempt++)); do
        if guest_exec test -f /home/ubuntu/.creation-copy-began; then break; fi
        kill -0 "$first" 2>/dev/null || break
        sleep 1
    done
    "$BINARY" --config "$cfg" up "$source" > "$tmpdir/creation-retry.log" 2>&1 &
    local second=$!
    sleep 2
    if guest_exec bash -c 'test -f ~/.creation-copy-began &&
        test "$(cat ~/.creation-attempts)" = old'; then
        pass "running retry waits while restart copies guest files"
    else
        fail "running retry waits while restart copies guest files"
    fi
    guest_exec touch /home/ubuntu/.creation-copy-release
    wait_for_creation_launcher "$first"
    wait_for_creation_launcher "$second"
    if wait "$first" && wait "$second" &&
        guest_exec bash -c 'test "$(cat ~/.creation-attempts)" = "$(printf "old\nrefreshed")"'; then
        pass "creation runs once after restart prerequisites finish"
    else
        fail "creation runs once after restart prerequisites finish"
        cat "$tmpdir/creation-restart.log" "$tmpdir/creation-retry.log"
    fi
}

# shellcheck disable=SC2016 # Guest shells must expand these expressions, not the host.
test_creation_failed_descendants() {
    echo ""
    echo "=== Phase: failed creation hook descendants ==="
    local inst_name="${INSTANCE}-descendants"
    local source="$tmpdir/creation-descendants" cfg="$tmpdir/creation-descendants.toml"
    mkdir -p "$source"
    cat > "$cfg" <<'TOML'
github = "off"
post_create = '''
sleep 600 >/dev/null 2>&1 &
echo $! >> "$HOME/.creation-descendants"
exit 1
'''
TOML
    STARTED_INSTANCES+=("$inst_name")
    GUEST_INSTANCE="$inst_name"
    local attempt
    for attempt in 1 2; do
        local args=()
        if [[ $attempt == 1 ]]; then args=(--name "$inst_name" --no-agents); fi
        if coop_fails --config "$cfg" up "$source" "${args[@]+"${args[@]}"}" &&
            [[ "$HARNESS_ERR" == *"global post_create failed"* ]] &&
            guest_exec bash -c 'test "$(wc -l < ~/.creation-descendants)" = "$1" &&
                while read -r pid; do
                    if kill -0 "$pid" 2>/dev/null; then exit 1; fi
                done < ~/.creation-descendants' _ "$attempt"; then
            pass "failed creation attempt $attempt terminates its background descendants"
        else
            fail "failed creation attempt $attempt terminates its background descendants" "$HARNESS_ERR"
        fi
    done
    unset GUEST_INSTANCE
    coop destroy "$inst_name"
    untrack_instance "$inst_name"
}

test_creation_hook_cancellation() {
    echo ""
    echo "=== Phase: creation hook cancellation and serialization ==="
    local inst_name="${INSTANCE}-cancel"
    local source="$tmpdir/creation-cancel-workspace" cfg="$tmpdir/creation-cancel.toml"
    mkdir -p "$source"
    cat > "$cfg" <<'TOML'
github = "off"
post_create = '''
echo attempt >> "$HOME/.creation-attempts"
if [ ! -f "$HOME/.creation-repaired" ]; then
    echo $$ > "$HOME/.creation-child"
    sleep 600 &
    echo $! > "$HOME/.creation-descendant"
    touch "$HOME/.creation-began"
    wait
fi
'''
TOML
    STARTED_INSTANCES+=("$inst_name")
    GUEST_INSTANCE="$inst_name"
    "$BINARY" --config "$cfg" up "$source" --name "$inst_name" --no-agents \
        > "$tmpdir/creation-launch.log" 2>&1 &
    local first=$!
    if ! wait_for_creation_marker "$first"; then
        fail "creation cancellation fixture reaches the running command"
        kill -TERM "$first" 2>/dev/null || true
        wait "$first" || true
        unset GUEST_INSTANCE
        return
    fi
    check_creation_cancellation "$first" "$source" "$cfg"
    unset GUEST_INSTANCE
    coop destroy "$inst_name"
    untrack_instance "$inst_name"
}

wait_for_creation_marker() {
    local launcher=$1
    for ((attempt = 0; attempt < 90; attempt++)); do
        if guest_exec test -f /home/ubuntu/.creation-began; then return 0; fi
        kill -0 "$launcher" 2>/dev/null || return 1
        sleep 1
    done
    return 1
}

# shellcheck disable=SC2016 # Guest shells must expand these expressions, not the host.
check_creation_cancellation() {
    local first=$1 source=$2 cfg=$3
    local child descendant
    child=$(guest_exec cat /home/ubuntu/.creation-child)
    descendant=$(guest_exec cat /home/ubuntu/.creation-descendant)
    guest_exec touch /home/ubuntu/.creation-repaired
    "$BINARY" --config "$cfg" up "$source" > "$tmpdir/creation-retry.log" 2>&1 &
    local second=$!
    sleep 2
    if guest_exec bash -c 'test "$(wc -l < ~/.creation-attempts)" = 1'; then
        pass "concurrent up waits for the active creation attempt"
    else
        fail "concurrent up waits for the active creation attempt"
    fi
    kill -INT "$first"
    wait_for_creation_launcher "$first"
    local first_rc=0 second_rc=0
    wait "$first" || first_rc=$?
    wait_for_creation_launcher "$second"
    wait "$second" || second_rc=$?
    if [[ $first_rc != 0 && $second_rc == 0 ]] &&
        guest_exec bash -c '! kill -0 "$1" 2>/dev/null && ! kill -0 "$2" 2>/dev/null &&
            test "$(wc -l < ~/.creation-attempts)" = 2' _ "$child" "$descendant"; then
        pass "cancellation reaps the guest command and a serialized retry completes"
    else
        fail "cancellation reaps the guest command and a serialized retry completes"
        cat "$tmpdir/creation-launch.log" "$tmpdir/creation-retry.log"
    fi
}

wait_for_creation_launcher() {
    local launcher=$1
    for ((attempt = 0; attempt < 200; attempt++)); do
        kill -0 "$launcher" 2>/dev/null || return 0
        sleep 0.1
    done
    fail "creation launcher exits within the cancellation/retry bound"
    kill -KILL "$launcher" 2>/dev/null || true
}

# ── Explicit guest files (--full only) ─────────────────────────

# shellcheck disable=SC2016 # Expand paths and inspect copied contents inside the guest.
test_guest_files() {
    echo ""
    echo "=== Phase: guest_files copies ==="
    local inst_name="${INSTANCE}-files"
    local source="$tmpdir/guest-files-source"
    local cfg="$tmpdir/guest-files.toml"
    prepare_guest_files_fixture "$source" "$cfg"
    if coop --config "$cfg" up "$source/workspace" --name "$inst_name" \
        --no-agents \
        --post-start 'test -f "$HOME/.config/coop-test-hooks/.input" && touch /tmp/files-ready'; then
        STARTED_INSTANCES+=("$inst_name")
        pass "guest_files copies with --no-agents before post_start"
    else
        fail "guest_files copies with --no-agents before post_start" "$HARNESS_ERR"
        return
    fi
    GUEST_INSTANCE="$inst_name"
    check_guest_files_initial_copy
    printf '%s\n' 'second' > "$source/hooks/.input"
    coop stop "$inst_name"
    if coop --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        guest_exec bash -c 'test "$(cat ~/.config/coop-test-hooks/.input)" = second &&
            test "$(cat ~/.config/coop-test-hooks/retained)" = guest-only'; then
        pass "guest_files refreshes on restart and retains guest-only files"
    else
        fail "guest_files refreshes on restart and retains guest-only files" "$HARNESS_ERR"
    fi
    coop stop "$inst_name"
    if coop --config "$cfg" start "$inst_name" --no-prompt &&
        guest_exec bash -c 'test "$(cat ~/.claude/CLAUDE.md)" = agent-bootstrap'; then
        pass "agent bootstrap runs after guest_files copies"
    else
        fail "agent bootstrap runs after guest_files copies" "$HARNESS_ERR"
    fi
    test_guest_files_reprovision "$inst_name" "$cfg" "$source"
    test_guest_files_symlink "$inst_name" "$cfg"
    unset GUEST_INSTANCE
    if coop destroy "$inst_name"; then
        untrack_instance "$inst_name"
    else
        fail "guest_files cleanup destroys the stopped instance" "$HARNESS_ERR"
    fi
    test_guest_files_live_mount
}

prepare_guest_files_fixture() {
    local source=$1 cfg=$2
    mkdir -p "$source/hooks" "$source/workspace" "$source/claude"
    printf '%s\n' 'first' > "$source/hooks/.input"
    printf '%s\n' 'executable' > "$source/hooks/run"
    chmod 555 "$source/hooks/run"
    ln -s .input "$source/hooks/link"
    printf '%s\n' 'single' > "$source/single"
    printf '%s\n' 'agent-bootstrap' > "$source/claude/CLAUDE.md"
    cat > "$cfg" <<TOML
 github = "off"
 [[guest_files]]
 source = "$source/hooks"
 destination = "~/.config/coop-test-hooks"
 [[guest_files]]
 source = "$source/single"
 destination = "~/.coop-test-file"
 [[guest_files]]
 source = "$source/single"
 destination = "~/.claude/CLAUDE.md"
 [claude]
 config_dir = "$source/claude"
 [codex]
 config_dir = false
 [grok]
 config_dir = false
TOML
}

# shellcheck disable=SC2016 # Inspect the guest snapshot and create guest-only content.
check_guest_files_initial_copy() {
    if guest_exec bash -c 'test -f /tmp/files-ready &&
        test "$(cat ~/.config/coop-test-hooks/.input)" = first &&
        test "$(cat ~/.config/coop-test-hooks/link)" = first &&
        test ! -L ~/.config/coop-test-hooks/link &&
        test "$(cat ~/.coop-test-file)" = single &&
        test "$(cat ~/.claude/CLAUDE.md)" = single &&
        test "$(stat -c %a ~/.config/coop-test-hooks/run)" = 700 &&
        test "$(stat -c %a ~/.coop-test-file)" = 600 &&
        mkdir -p ~/.config/coop-test-neighbor && touch ~/.config/coop-test-neighbor/settings &&
        echo guest-only > ~/.config/coop-test-hooks/retained'; then
        pass "guest_files preserves contents and modes and leaves neighboring config writable"
    else
        fail "guest_files preserves contents and modes and leaves neighboring config writable"
    fi
}

# shellcheck disable=SC2016 # Inspect restored copies inside the guest.
test_guest_files_reprovision() {
    local inst_name=$1 cfg=$2 source=$3
    if ! guest_exec bash -c 'echo old-disk > ~/.coop-guest-files-old-disk &&
        test "$(cat ~/.coop-guest-files-old-disk)" = old-disk'; then
        fail "seed guest_files reprovision disk witness" "stderr: $(guest_stderr)"
        return
    fi
    printf '%s\n' 'reprovision-directory' > "$source/hooks/.input"
    printf '%s\n' 'reprovision-file' > "$source/single"
    if coop --config "$cfg" restore "$inst_name" --reprovision --no-agents --no-prompt -y; then
        pass "guest_files restore --reprovision exits 0"
    else
        fail "guest_files restore --reprovision exits 0" "$HARNESS_ERR"
        return
    fi
    if guest_exec bash -c 'test ! -e ~/.coop-guest-files-old-disk'; then
        pass "guest_files reprovision replaces the guest disk"
    else
        fail "guest_files reprovision replaces the guest disk" "stderr: $(guest_stderr)"
    fi
    if guest_exec bash -c 'test "$(cat ~/.config/coop-test-hooks/.input)" = reprovision-directory &&
        test "$(cat ~/.coop-test-file)" = reprovision-file'; then
        pass "guest_files reprovision restores directory and file mappings"
    else
        fail "guest_files reprovision restores directory and file mappings" \
            "stderr: $(guest_stderr)"
    fi
}

test_guest_files_symlink() {
    local inst_name=$1 cfg=$2
    guest_exec bash -c 'mkdir -p ~/coop-test-elsewhere &&
        ln -s ~/coop-test-elsewhere ~/.config/coop-test-hooks/unsafe'
    coop stop "$inst_name"
    if coop_fails --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        [[ "$HARNESS_ERR" == *"destination contains a symlink"* ]]; then
        pass "guest_files refuses existing destination symlinks on restart"
    else
        fail "guest_files refuses existing destination symlinks on restart" "$HARNESS_ERR"
    fi
}

test_guest_files_live_mount() {
    if [[ $(uname -s) != Darwin ]]; then
        skip "guest_files live-mount guard (Lima only)"
        return
    fi
    local inst_name="${INSTANCE}-files-mount"
    local source="$tmpdir/guest-files-mounted"
    local cfg="$tmpdir/guest-files-mount.toml"
    mkdir -p "$source/workspace" "$source/shared" "$source/copy"
    printf '%s\n' 'host-original' > "$source/shared/sentinel"
    printf '%s\n' 'must-not-copy' > "$source/copy/sentinel"
    if coop up "$source/workspace" --name "$inst_name" --no-agents \
        --extra-mount "$source/shared:/files-shared"; then
        STARTED_INSTANCES+=("$inst_name")
    else
        fail "guest_files live-mount fixture starts" "$HARNESS_ERR"
        return
    fi
    coop stop "$inst_name"
    cat > "$cfg" <<TOML
 github = "off"
 [[guest_files]]
 source = "$source/copy"
 destination = "/files-shared"
TOML
    if coop_fails --config "$cfg" start "$inst_name" --no-agents --no-prompt &&
        [[ "$HARNESS_ERR" == *"destination overlaps a live host mount"* ]] &&
        [[ $(cat "$source/shared/sentinel") == host-original ]]; then
        pass "guest_files restart rejects persisted live mounts without changing host files"
    else
        fail "guest_files restart rejects persisted live mounts without changing host files" "$HARNESS_ERR"
    fi
    coop destroy "$inst_name"
    untrack_instance "$inst_name"
}

# ── post_start hook (--full only) ──────────────────────────────

test_post_start() {
    echo ""
    echo "=== Phase: post_start hook ==="

    local inst_name="${INSTANCE}-poststart"
    local marker="/tmp/coop-post-start-$$.marker"

    local post_ws="$tmpdir/${inst_name}-ws"
    local post_data="$tmpdir/${inst_name}-data"
    mkdir -p "$post_ws" "$post_data"
    printf '%s\n' 'workspace-ready' > "$post_ws/input.txt"
    printf '%s\n' 'mount-ready' > "$post_data/input.txt"
    printf '%s\n' 'set -eu' 'cat /workspace/input.txt /post-start-data/input.txt' \
        > "$post_ws/setup.sh"
    if coop up "$post_ws" --name "$inst_name" --no-agents \
        --extra-mount "$post_data:/post-start-data" \
        --post-start "bash /workspace/setup.sh > $marker"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up --post-start exits 0"
    else
        fail "up --post-start exits 0" "exit code: $?"
        return
    fi

    GUEST_INSTANCE="$inst_name"
    local seen
    seen=$(guest_exec cat "$marker" 2>/dev/null) || seen=""
    unset GUEST_INSTANCE

    if [[ "$seen" == $'workspace-ready\nmount-ready' ]]; then
        pass "post-start reads copied workspace and extra mount contents"
    else
        fail "post-start reads copied workspace and extra mount contents" "got: '$seen'"
    fi

    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
    test_post_start_mount
    test_post_start_failure
}

test_post_start_mount() {
    local inst_name="${INSTANCE}-poststart-mount"
    local marker="/tmp/coop-mount-post-start-$$.marker"
    local mount_dir="$tmpdir/${inst_name}-data"
    mkdir -p "$mount_dir"
    printf '%s\n' 'mount-only-ready' > "$mount_dir/input.txt"

    if coop up "$mount_dir" --name "$inst_name" --no-agents --mount \
        --post-start "cat /workspace/input.txt > $marker"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up with mount-only post-start exits 0"
    else
        fail "up with mount-only post-start exits 0" "exit code: $?"
        return
    fi

    GUEST_INSTANCE="$inst_name"
    local seen
    seen=$(guest_exec cat "$marker" 2>/dev/null) || seen=""
    unset GUEST_INSTANCE

    if [[ "$seen" == "mount-only-ready" ]]; then
        pass "post-start reads mount-only contents during startup"
    else
        fail "post-start reads mount-only contents during startup" "got: '$seen'"
    fi

    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"
}

test_post_start_failure() {
    # Verify a failing hook does not fail `coop up` (warn-and-continue).
    local fail_inst="${INSTANCE}-poststart-fail"
    local fail_ws="$tmpdir/${fail_inst}-ws"
    mkdir -p "$fail_ws"
    if coop up "$fail_ws" --name "$fail_inst" --no-agents \
        --post-start "false; exit 1"; then
        STARTED_INSTANCES+=("$fail_inst")
        pass "up succeeds when --post-start fails (warn-and-continue)"
    else
        fail "up succeeds when --post-start fails" "exit code: $?"
    fi

    coop destroy "$fail_inst" 2>/dev/null || true
    untrack_instance "$fail_inst"
}

# ── Provision failure test (--full only) ───────────────────────

test_provision_failure() {
    echo ""
    echo "=== Phase: provision failure detection ==="

    # Reuse the exact default-image definition built by test_setup. Omitting
    # the suite profiles here changes the provision hash and legitimately makes
    # the Lima image stale, which cannot be attributed to the named failure.
    local default_setup=(setup -y)
    if [[ -n "$PROFILES" ]]; then
        default_setup+=(--profile "$PROFILES")
    fi
    if coop "${default_setup[@]}" \
        && [[ "$HARNESS_ERR" == *"Template rootfs: up to date"* \
            || "$HARNESS_ERR" == *"Golden image 'default': up to date"* ]]; then
        pass "default image is complete before another image fails"
    else
        fail "default image is complete before another image fails" \
            "setup did not reuse the existing image: $HARNESS_ERR"
    fi

    # Inject a failure into the provision script via env var.
    # The coop checks COOP_TEST_INJECT_PROVISION_FAILURE and
    # appends 'exit 1' to the provision script before cleanup.
    # Use a separate image so the already-built default stays available.
    local failed_image="provision-failure-$$"
    local rc=0
    local err
    COOP_TEST_INJECT_PROVISION_FAILURE=1 "$BINARY" --config "$SUITE_CONFIG" setup -y \
        --image "$failed_image" >/dev/null 2>"$tmpdir/pf-stderr" || rc=$?
    err=$(cat "$tmpdir/pf-stderr")

    if [[ $rc -ne 0 ]]; then
        pass "setup fails when provision script fails (exit $rc)"
    else
        fail "setup fails when provision script fails" "expected non-zero exit, got 0"
        coop images --delete "$failed_image" >/dev/null 2>&1 || true
        return
    fi

    # Error message should mention the failure clearly (check stderr
    # separately — stdout can be enormous with apt output, and piping
    # the combined string through echo+grep can lose content)
    if grep -qi "provision.*fail\|failed\|error" "$tmpdir/pf-stderr"; then
        pass "error message mentions failure"
    else
        fail "error message mentions failure" "stderr: $err"
    fi

    # The failure must not damage the default template. Its normal setup path
    # should reuse the completed image, and a new VM must still boot from it.
    if coop "${default_setup[@]}" \
        && [[ "$HARNESS_ERR" == *"Template rootfs: up to date"* \
            || "$HARNESS_ERR" == *"Golden image 'default': up to date"* ]]; then
        pass "default image remains complete after another image fails"
    else
        fail "default image remains complete after another image fails" \
            "setup did not reuse the existing image: $HARNESS_ERR"
    fi

    local inst_name="${INSTANCE}-after-provision-failure"
    local workspace="$tmpdir/$inst_name-ws"
    mkdir -p "$workspace"
    if coop up "$workspace" --name "$inst_name" --no-agents; then
        STARTED_INSTANCES+=("$inst_name")
        if coop exec "$inst_name" -- true; then
            pass "default image boots after another image fails"
        else
            fail "default image boots after another image fails" "stderr: $HARNESS_ERR"
        fi
        coop destroy "$inst_name" >/dev/null 2>&1 || true
        untrack_instance "$inst_name"
    else
        fail "default image boots after another image fails" "stderr: $HARNESS_ERR"
    fi
    coop images --delete "$failed_image" >/dev/null 2>&1 || true
}

# ── Removed devcontainer CLI (pre-VM) ─────────────────────────

test_removed_devcontainer_cli() {
    echo ""
    echo "=== Phase: removed devcontainer CLI ==="
    if coop_fails devcontainer check missing.json \
        && [[ "$HARNESS_ERR" == *"unrecognized subcommand 'devcontainer'"* ]]; then
        pass "devcontainer subcommand is rejected"
    else
        fail "devcontainer subcommand is rejected" "stderr: $HARNESS_ERR"
    fi
    if coop_fails up --devcontainer missing.json \
        && [[ "$HARNESS_ERR" == *"unexpected argument '--devcontainer'"* ]]; then
        pass "up --devcontainer is rejected"
    else
        fail "up --devcontainer is rejected" "stderr: $HARNESS_ERR"
    fi
}

# ── Guest user CLI validation (pre-VM) ────────────────────────

test_guest_user_validation() {
    echo ""
    echo "=== Phase: --guest-user CLI validation ==="

    # `root` is rejected by the GuestUser validator: coop requires an
    # unprivileged uid-1000 account.
    if coop_fails setup -y --guest-user root; then
        pass "setup --guest-user root is rejected"
    else
        fail "setup --guest-user root is rejected" "should have failed"
    fi

    # Uppercase and other non-POSIX-portable characters are rejected.
    if coop_fails setup -y --guest-user Vscode; then
        pass "setup --guest-user with uppercase rejected"
    else
        fail "setup --guest-user with uppercase rejected" "should have failed"
    fi

    # `--guest-user` is only on `setup` — the rest of the lifecycle
    # reads the persisted value. clap should reject the flag on `start`.
    if coop_fails start "${INSTANCE}-gu-flag" --guest-user vscode --no-agents; then
        if grep -qi "unexpected\|unknown\|unrecognized\|--guest-user" <<< "$HARNESS_ERR"; then
            pass "start --guest-user is rejected as unknown flag"
        else
            fail "start --guest-user is rejected as unknown flag" "unexpected error: $HARNESS_ERR"
        fi
    else
        fail "start --guest-user is rejected as unknown flag" "should have failed"
    fi
}

test_pull_cli_validation() {
    echo ""
    echo "=== Phase: pull CLI validation ==="

    if coop_fails pull --exclude-git; then
        if grep -qi "unexpected\|unknown\|unrecognized\|--exclude-git" <<< "$HARNESS_ERR"; then
            pass "pull --exclude-git is rejected as an unknown flag"
        else
            fail "pull --exclude-git is rejected as an unknown flag" \
                "unexpected error: $HARNESS_ERR"
        fi
    else
        fail "pull --exclude-git is rejected as an unknown flag" \
            "pull unexpectedly accepted a no-op flag"
    fi
}

# ── Alternate guest user lifecycle (--full only) ──────────────

test_guest_user_alt() {
    echo ""
    echo "=== Phase: alternate guest user ==="

    local img_name="test-altuser-$$"
    local inst_name="${INSTANCE}-altuser"
    local alt_user="vscode"

    # Setup a separate image whose `template-config.json` should record
    # guest_user=vscode and whose first boot should create the vscode
    # account at uid 1000.
    if coop setup -y --image "$img_name" --guest-user "$alt_user"; then
        pass "setup --guest-user $alt_user exits 0"
    else
        fail "setup --guest-user $alt_user exits 0" "exit code: $? stderr: $HARNESS_ERR"
        return
    fi

    # template-config.json must serialize the configured user — this is
    # what start/shell/exec read on subsequent invocations.
    local tc_path="$HOME/.coop/images/$img_name/template-config.json"
    if [[ -f "$tc_path" ]]; then
        if grep -q "\"guest_user\": *\"$alt_user\"" "$tc_path"; then
            pass "template-config.json records guest_user=$alt_user"
        else
            fail "template-config.json records guest_user=$alt_user" "contents: $(cat "$tc_path")"
        fi
    else
        skip "template-config.json records guest_user=$alt_user" "config at $tc_path not found"
    fi

    # Create an instance from the alt-user image — no `--guest-user` flag
    # here on purpose; coop must read the persisted value.
    local alt_ws="$tmpdir/${inst_name}-ws" alt_mount="$tmpdir/${inst_name}-mount"
    mkdir -p "$alt_ws" "$alt_mount"
    echo "alternate user mount" > "$alt_mount/marker"
    if coop up "$alt_ws" --name "$inst_name" --no-agents --image "$img_name" \
            --extra-mount "$alt_mount:/data/project"; then
        STARTED_INSTANCES+=("$inst_name")
        pass "up (alt-user image) exits 0"
    else
        fail "up (alt-user image) exits 0" "exit code: $? stderr: $HARNESS_ERR"
        coop images --delete "$img_name" 2>/dev/null || true
        return
    fi

    GUEST_INSTANCE="$inst_name"

    if guest_exec test -f /data/project/marker && guest_exec touch /data/project/guest-write; then
        pass "extra mount is populated and writable by $alt_user"
    else
        fail "extra mount is populated and writable by $alt_user" "$(guest_stderr)"
    fi

    # whoami via SSH — this is the highest-signal assertion. If any
    # SshTarget construction site still hardcoded `ubuntu`, the session
    # would either fail to authenticate or land on the wrong account.
    local whoami_out
    if whoami_out=$(guest_exec whoami); then
        if [[ "$whoami_out" == "$alt_user" ]]; then
            pass "guest user is '$alt_user'"
        else
            fail "guest user is '$alt_user'" "got: $whoami_out"
        fi
    else
        fail "guest user is '$alt_user'" "ssh failed; stderr: $(guest_stderr)"
    fi

    # HOME should resolve to the alt user's directory.
    local home
    if home=$(guest_exec printenv HOME); then
        if [[ "$home" == "/home/$alt_user" ]]; then
            pass "HOME is /home/$alt_user"
        else
            fail "HOME is /home/$alt_user" "got: $home"
        fi
    else
        fail "HOME is /home/$alt_user" "printenv failed"
    fi

    # /workspace ownership tracks the configured user.
    local ws_owner
    if ws_owner=$(guest_exec stat -c '%U' /workspace); then
        if [[ "$ws_owner" == "$alt_user" ]]; then
            pass "/workspace owned by $alt_user"
        else
            fail "/workspace owned by $alt_user" "owner: $ws_owner"
        fi
    else
        fail "/workspace owned by $alt_user" "stat failed"
    fi

    # The Claude installer writes to ~/.local/bin under the configured
    # user's home, not /home/ubuntu. This is exactly the bake-time path
    # that `GuestUser::claude_bin` resolves at runtime.
    if guest_exec test -x "/home/$alt_user/.local/bin/claude"; then
        pass "claude binary at /home/$alt_user/.local/bin/claude"
    else
        skip "claude binary at /home/$alt_user/.local/bin/claude" \
            "not installed in this image (no Claude profile)"
    fi

    check_native_codex
    if coop agent update "$inst_name" --agent codex; then
        pass "agent update --agent codex uses the configured guest user"
    else
        fail "agent update --agent codex uses the configured guest user" "stderr: $HARNESS_ERR"
    fi
    check_native_codex

    # The alt user must be in sudo + docker groups so the lifecycle
    # parity with `ubuntu` actually holds.
    local groups_out
    if groups_out=$(guest_exec groups); then
        if echo "$groups_out" | grep -qw docker && echo "$groups_out" | grep -qw sudo; then
            pass "$alt_user is in sudo and docker groups"
        else
            fail "$alt_user is in sudo and docker groups" "groups: $groups_out"
        fi
    else
        fail "$alt_user is in sudo and docker groups" "stderr: $(guest_stderr)"
    fi

    # Passwordless sudo for the alt user (the sudoers drop-in is keyed
    # by the configured user name).
    local sudo_out
    if sudo_out=$(guest_exec sudo whoami); then
        if [[ "$sudo_out" == "root" ]]; then
            pass "$alt_user has passwordless sudo"
        else
            fail "$alt_user has passwordless sudo" "got: $sudo_out"
        fi
    else
        fail "$alt_user has passwordless sudo" "stderr: $(guest_stderr)"
    fi

    unset GUEST_INSTANCE

    # Stop + restart — the restart path reads the persisted user via a
    # different code path (`start_existing` + `wait_for_lima_ssh`), so
    # this catches drift between the two SSH-target sites.
    if coop stop "$inst_name"; then
        pass "stop alt-user instance exits 0"
    else
        fail "stop alt-user instance exits 0" "exit code: $?"
    fi

    if coop start "$inst_name"; then
        pass "restart alt-user instance exits 0"
    else
        fail "restart alt-user instance exits 0" "exit code: $? stderr: $HARNESS_ERR"
    fi

    GUEST_INSTANCE="$inst_name"
    if whoami_out=$(guest_exec whoami); then
        if [[ "$whoami_out" == "$alt_user" ]]; then
            pass "whoami after restart still '$alt_user'"
        else
            fail "whoami after restart still '$alt_user'" "got: $whoami_out"
        fi
    else
        fail "whoami after restart still '$alt_user'" "stderr: $(guest_stderr)"
    fi
    unset GUEST_INSTANCE

    # Cleanup
    coop destroy "$inst_name" 2>/dev/null || true
    untrack_instance "$inst_name"

    if coop images --delete "$img_name"; then
        pass "images --delete $img_name exits 0"
    else
        fail "images --delete $img_name exits 0" "exit code: $?"
    fi
}

# Emit per-test elapsed time for both local runs and CI shard logs.
run_timed_test() {
    local started=$SECONDS
    "$@"
    printf 'TIMING test:%s %ds\n' "$1" "$((SECONDS - started))"
}

# ── Main ──────────────────────────────────────────────────────

test_web_editor() {
    echo ""
    echo "=== Phase: web editor ==="
    local probe name="${1:-$INSTANCE}"
    probe="$(dirname "$0")/integration-web-editor.py"
    if python3 "$probe" --binary "$BINARY" --name "$name" --config "$SUITE_CONFIG"; then
        pass "browser editor installation, authentication, restart and cleanup"
    else
        fail "browser editor installation, authentication, restart and cleanup"
    fi
}

main() {
    echo "coop integration tests"
    echo "================================"
    echo "Binary:   $BINARY"
    echo "Instance: $INSTANCE"
    echo "Profiles: ${PROFILES:-<none>}"
    echo "Shard:    $SHARD"
    echo "Full:     $( [[ "$FULL" == "1" ]] && echo "yes" || echo "no (use --full for workspace/multi-instance tests)" )"
    echo ""

    tmpdir=$(mktemp -d)

    # Isolate the suite from the developer's ~/.grok. A real host tree can
    # hold gigabytes of skills, venvs, and git lore; Linux CI usually has
    # none, so the same suite would pass there and fail here. Phases that
    # need a host copy pass their own --config with a fixture directory.
    SUITE_CONFIG="$tmpdir/suite-config.toml"
    cat > "$SUITE_CONFIG" <<'EOF'
[grok]
config_dir = false

[vm]
firecracker_control = "vsock"
EOF

    verify_binary

    # Pre-VM tests
    run_timed_test test_validate
    run_timed_test test_invalid_names
    run_timed_test test_mem_floor
    run_timed_test test_profiles_cli
    run_timed_test test_completions
    run_timed_test test_removed_devcontainer_cli
    run_timed_test test_guest_user_validation
    run_timed_test test_pull_cli_validation

    if [[ "$SHARD" == selective ]]; then
        run_timed_test test_selective_image
        run_timed_test test_builder_failure_recovery
        summary
        return
    fi

    # Setup + primary instance
    run_timed_test test_setup
    # Keep the stateful primary-instance sequence together. Extended phases
    # below create their own instances and only need the shared golden image.
    if [[ "$SHARD" == all || "$SHARD" == lifecycle ]]; then
        run_timed_test test_up_creates_primary_instance
        run_timed_test test_firecracker_rejects_pid_outside_service_cgroup
        run_timed_test test_failed_firecracker_exec_preserves_disk_and_cleans_tap
        run_timed_test test_abrupt_launcher_exit_keeps_supervised_vm_manageable
        run_timed_test test_private_storage
        run_timed_test test_start_rejects_missing_instance
        run_timed_test test_duplicate_name
        run_timed_test test_status_running
        run_timed_test test_list_running
        run_timed_test test_running_vm_completions
        run_timed_test test_auto_resolve_running
        run_timed_test test_shell_connectivity
        run_timed_test test_firecracker_vsock_transport
        run_timed_test test_ssh_config
        run_timed_test test_editor
        run_timed_test test_web_editor
        run_timed_test test_exec
        run_timed_test test_claude_bin_path
        run_timed_test test_grok_bin_path
        run_timed_test test_grok_settings_merge
        run_timed_test test_claude_settings_merge
        run_timed_test test_claude_onboarding_seed
        run_timed_test test_codex_bin_path
        run_timed_test test_codex_account_auth_support
        run_timed_test test_codex_chatgpt_mode
        run_timed_test test_codex_sandbox_bypass
        run_timed_test test_program_status
        run_timed_test test_agent_update
        run_timed_test test_github_token_forwarding
        run_timed_test test_term_handling
        run_timed_test test_guest_environment
        run_timed_test test_sudo
        run_timed_test test_network
        run_timed_test test_docker
        run_timed_test test_logs
        run_timed_test test_profiles
        run_timed_test test_guest_fingerprint
        run_timed_test test_vsock_control_without_guest_network
        run_timed_test test_firecracker_isolated_network_mode
        run_timed_test test_legacy_firecracker_control_compatibility

        # Stop + restart + stopped-state verification
        run_timed_test test_stop_preserves_recent_writes
        run_timed_test test_stop
        run_timed_test test_stop_idempotency
        run_timed_test test_auto_resolve_stopped
        run_timed_test test_status_stopped
        run_timed_test test_agent_status_stopped
        run_timed_test test_list_stopped
        run_timed_test test_stopped_vm_completions
        run_timed_test test_resize_disk_size
        run_timed_test test_resize_retry_firecracker
        run_timed_test test_resize_disk_start
        run_timed_test test_reconfigure
        if [[ "$SHARD" == all ]]; then
            run_timed_test test_commit_restore
        fi
        run_timed_test test_private_storage
        run_timed_test test_restart_stopped
        run_timed_test test_restart_rejects_ignored_flags
        run_timed_test test_restore_reprovision
        run_timed_test test_destroy
        run_timed_test test_auto_resolve_no_instances
        run_timed_test test_list_empty

        # Idempotency: re-run commands that should be safe to repeat
        run_timed_test test_idempotency

    fi

    if [[ "$SHARD" == features ]]; then
        # Commit/restore needs a stopped primary instance but none of the
        # preceding lifecycle phases. Keep its image and VM state on this runner.
        run_timed_test test_up_creates_primary_instance
        if ! coop stop "$INSTANCE"; then
            fail "stop primary instance before commit/restore" "$HARNESS_ERR"
        fi
        run_timed_test test_commit_restore
        run_timed_test test_destroy
    fi

    # Extended tests (each manages its own instance lifecycle)
    if [[ "$FULL" == "1" && ( "$SHARD" == all || "$SHARD" == workspace ) ]]; then
        run_timed_test test_up_larger_firecracker_disk
        run_timed_test test_project_agent_workflow
        run_timed_test test_up_project_workflow
        run_timed_test test_git_repo
        run_timed_test test_host_mount
        run_timed_test test_lima_mount_state_boundary
        run_timed_test test_host_mount_custom_guest_path
        run_timed_test test_port_forwards
        run_timed_test test_workspace_sync
        run_timed_test test_appledouble_sidecars
        run_timed_test test_multi_instance
        run_timed_test test_custom_profiles
        run_timed_test test_builtin_profile_plugins
        run_timed_test test_post_start
        run_timed_test test_creation_hooks
        run_timed_test test_creation_hook_cancellation
        run_timed_test test_creation_failed_descendants
        run_timed_test test_creation_restart_serialization

    fi

    if [[ "$FULL" == "1" && ( "$SHARD" == all || "$SHARD" == features ) ]]; then
        run_timed_test test_builtin_profiles
        run_timed_test test_guest_files
        run_timed_test test_config_dir
    fi

    if [[ "$FULL" == "1" && ( "$SHARD" == all || "$SHARD" == config ) ]]; then
        # This image/instance lifecycle is independent of the workspace phases.
        run_timed_test test_guest_user_alt

        # Local marketplace directory copy
        run_timed_test test_local_marketplace

        # github = "pat" mode + per-repo token forwarding (uses a stub image)
        run_timed_test test_github_pat_forwarding
        run_timed_test test_no_github

        # [guest_env] config block + literal-over-forwarded precedence
        run_timed_test test_guest_env_config

        # coop model local/remote: local-model wiring lands and reverts
        run_timed_test test_local_model

        # credential-injecting proxy (#411): guest wiring, key suppression,
        # capability gate, teardown — Anthropic + OpenAI/Codex
        run_timed_test test_proxy

        # Interrupted setup: SIGKILL mid-build, verify clean recovery
        run_timed_test test_interrupted_setup

        # Provision failure uses a separate image and checks the default.
        # Run before destroy --all, which removes all images.
        run_timed_test test_provision_failure

        # destroy --all wipes every coop-managed instance on the host,
        # not just ones this run created. Gate behind an opt-in env var
        # so dev machines aren't silently cleared. Run last because it
        # also removes the golden image.
        if [[ "${COOP_TEST_DESTRUCTIVE:-0}" == "1" ]]; then
            run_timed_test test_destroy_all
            echo ""
            echo "NOTE: destroy --all removed the golden image."
            echo "      Run 'coop setup -y' before next use."
        else
            echo ""
            echo "=== Phase: destroy --all ==="
            skip "destroy --all (set COOP_TEST_DESTRUCTIVE=1 to enable)"
        fi
    fi

    if [[ "${COOP_TEST_REQUIRE_PROXY:-0}" == 1 && "$proxy_phase_ran" != 1 ]]; then
        fail "credential-proxy phase ran" "required release phase did not complete"
    fi
    summary
}

main
