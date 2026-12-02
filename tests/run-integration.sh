#!/usr/bin/env bash
set -euo pipefail

# Runner for coop integration tests.
#
# Usage:
#   Local:   ./tests/run-integration.sh [test flags...]
#   Remote:  ./tests/run-integration.sh --remote user@host [test flags...]
#
# Local mode builds the binary and runs tests/integration.sh directly.
# Remote mode detects the remote host's architecture, cross-compiles
# the matching musl binary, copies it and the test script, and runs tests there.
#
# --full also runs integration-network.sh on the test host before the VM suite.
# COOP_TEST_SKIP_BRIDGE=1 avoids that duplicate gate in the KVM matrix, where
# regular CI already runs it on pull requests and pushes.
# --require-proxy requires full mode and fails if proxy prerequisites or the
# proxy phase are missing. Other flags besides --remote reach integration.sh.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TEST_SCRIPT="$SCRIPT_DIR/integration.sh"
BUILD_SCRIPT="$SCRIPT_DIR/build-binary.sh"

REMOTE_HOST=""
FULL="${TEST_FULL:-0}"
REQUIRE_PROXY=0
FORWARD_ARGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --help|-h)
            echo "Usage: $0 [--remote user@host] [--require-proxy] [test flags...]"
            echo "The runner builds coop. --require-proxy requires --full."
            exec "$TEST_SCRIPT" --help
            ;;
        --remote)
            [[ -n "${2:-}" && "$2" != -* ]] || { echo "--remote requires an SSH host" >&2; exit 2; }
            REMOTE_HOST="$2"; shift 2 ;;
        --full)    FULL=1; FORWARD_ARGS+=("$1"); shift ;;
        --require-proxy) REQUIRE_PROXY=1; shift ;;
        *)         FORWARD_ARGS+=("$1"); shift ;;
    esac
done

if [[ "$REQUIRE_PROXY" == 1 && "$FULL" != 1 ]]; then
    echo "--require-proxy requires --full" >&2
    exit 1
fi

# ── Local mode ───────────────────────────────────────────────────

if [[ -z "$REMOTE_HOST" ]]; then
    if [[ "$FULL" == "1" && "${COOP_TEST_SKIP_BRIDGE:-0}" != 1 ]]; then
        echo "Running bridge isolation integration test..."
        "$SCRIPT_DIR/integration-network.sh"
    fi

    echo "Building coop (release)..."
    build_started=$SECONDS
    BINARY=$(bash "$BUILD_SCRIPT" coop --release --manifest-path "$PROJECT_DIR/Cargo.toml")
    printf 'TIMING build:coop %ds\n' "$((SECONDS - build_started))"

    # coop-proxy (issue #411) is a separate workspace member — it needs cmake
    # (aws-lc-rs), so it is intentionally not a default member. Build it
    # best-effort for developer runs; release runs require it to build.
    build_started=$SECONDS
    stage=""
    if ! bash "$BUILD_SCRIPT" coop-proxy --release --manifest-path "$PROJECT_DIR/Cargo.toml" >/dev/null; then
        if [[ "$REQUIRE_PROXY" == 1 ]]; then
            echo "ERROR: coop-proxy is required for this integration run" >&2
            exit 1
        fi
        echo "warning: coop-proxy build failed — proxy phase will skip" >&2
        # A previous build may have left a companion alongside coop.
        if [[ -e "$(dirname "$BINARY")/coop-proxy" ]]; then
            stage=$(mktemp -d)
            trap 'rm -rf "$stage"' EXIT
            cp "$BINARY" "$stage/coop"
            BINARY="$stage/coop"
        fi
    fi
    printf 'TIMING build:coop-proxy %ds\n' "$((SECONDS - build_started))"

    export COOP_TEST_REQUIRE_PROXY="$REQUIRE_PROXY"
    set -- "$TEST_SCRIPT" --binary "$BINARY" "${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}"
    if [[ -z "$stage" ]]; then
        exec "$@"
    fi
    "$@"
    exit
fi

# ── Remote mode ──────────────────────────────────────────────────

REMOTE_OS=$(ssh -- "$REMOTE_HOST" uname -s)
REMOTE_ARCH=$(ssh -- "$REMOTE_HOST" uname -m)

case "$REMOTE_OS-$REMOTE_ARCH" in
    Linux-x86_64)   TARGET="x86_64-unknown-linux-musl" ;;
    Linux-aarch64)  TARGET="aarch64-unknown-linux-musl" ;;
    Darwin-arm64)   TARGET="aarch64-apple-darwin" ;;
    Darwin-x86_64)  TARGET="x86_64-apple-darwin" ;;
    *)              echo "Unsupported remote platform: $REMOTE_OS $REMOTE_ARCH" >&2; exit 1 ;;
esac

echo "Cross-compiling coop for $TARGET..."
build_started=$SECONDS
LOCAL_BINARY=$(bash "$BUILD_SCRIPT" coop --release --target "$TARGET" \
    --manifest-path "$PROJECT_DIR/Cargo.toml")
printf 'TIMING build:coop %ds\n' "$((SECONDS - build_started))"

# coop-proxy (issue #411) links aws-lc-rs, which builds C via cmake — a
# cross-arch build to a foreign libc is fragile. Try a local cross-build first
# (works when the host and remote share an arch); otherwise build it natively
# ON the remote, which by definition supports its own arch. Either way the
# binary lands next to coop so `coop` can spawn it. Developer runs may skip
# the proxy phase if neither build succeeds; required mode fails instead.
build_proxy_on_remote=1
build_started=$SECONDS
if LOCAL_PROXY=$(bash "$BUILD_SCRIPT" coop-proxy --release --target "$TARGET" \
    --manifest-path "$PROJECT_DIR/Cargo.toml"); then
    build_proxy_on_remote=0
    echo "Built coop-proxy locally for $TARGET."
else
    echo "Local coop-proxy cross-build unavailable — will build it natively on the remote."
fi
printf 'TIMING build:coop-proxy-local %ds\n' "$((SECONDS - build_started))"

REMOTE_DIR=$(ssh -- "$REMOTE_HOST" mktemp -d)
source_archive=""
trap '[[ -z "$source_archive" ]] || rm -f "$source_archive"; ssh -- "$REMOTE_HOST" rm -rf "$REMOTE_DIR"' EXIT

echo "Copying binary and test script to $REMOTE_HOST:$REMOTE_DIR..."
scp -q -- "$LOCAL_BINARY" "$TEST_SCRIPT" "$PROJECT_DIR/src/seatbelt-proxy.sb" "$REMOTE_HOST:$REMOTE_DIR/"
scp -q -- "$PROJECT_DIR/tests/integration-web-editor.py" "$REMOTE_HOST:$REMOTE_DIR/"

# The full network gate and proxy fallback build on the remote. Include tracked
# working-tree edits so those gates test the same code as coop.
if [[ "$build_proxy_on_remote" == "1" || ( "$FULL" == "1" && "${COOP_TEST_SKIP_BRIDGE:-0}" != 1 ) ]]; then
    source_archive=$(mktemp "${TMPDIR:-/tmp}/coop-integration-src.XXXXXX.tar.gz")
    (
        cd "$PROJECT_DIR"
        git ls-files -z | tar --null -czf "$source_archive" -T -
    )
    scp -q -- "$source_archive" "$REMOTE_HOST:$REMOTE_DIR/coop-src.tar.gz"
    rm -f "$source_archive"
    source_archive=""
    # shellcheck disable=SC2029 # $REMOTE_DIR is a mktemp path
    ssh -- "$REMOTE_HOST" "mkdir -p '$REMOTE_DIR/src' && tar xzf '$REMOTE_DIR/coop-src.tar.gz' -C '$REMOTE_DIR/src'"
fi

if [[ "$FULL" == "1" && "${COOP_TEST_SKIP_BRIDGE:-0}" != 1 ]]; then
    echo "Running bridge isolation integration test on $REMOTE_HOST..."
    # shellcheck disable=SC2029 # $REMOTE_DIR is a mktemp path
    ssh -- "$REMOTE_HOST" "
        set -e
        . \"\$HOME/.cargo/env\" 2>/dev/null || true
        cd '$REMOTE_DIR/src'
        ./tests/integration-network.sh
    "
fi

if [[ "$build_proxy_on_remote" == "0" ]]; then
    scp -q -- "$LOCAL_PROXY" "$REMOTE_HOST:$REMOTE_DIR/"
else
    # The proxy fallback requires cargo + cmake + a C compiler.
    scp -q -- "$BUILD_SCRIPT" "$REMOTE_HOST:$REMOTE_DIR/"
    echo "Building coop-proxy natively on $REMOTE_HOST..."
    build_started=$SECONDS
    # shellcheck disable=SC2029 # $REMOTE_DIR is a mktemp path; expand client-side
    ssh -- "$REMOTE_HOST" "
        set -e
        . \"\$HOME/.cargo/env\" 2>/dev/null || true
        cd '$REMOTE_DIR/src'
        proxy_path=\$(bash '$REMOTE_DIR/build-binary.sh' coop-proxy --release)
        cp -- \"\$proxy_path\" '$REMOTE_DIR/coop-proxy'
    " || {
        if [[ "$REQUIRE_PROXY" == 1 ]]; then
            echo "ERROR: coop-proxy is required for this integration run" >&2
            exit 1
        fi
        echo "warning: coop-proxy build on remote failed (needs cargo + cmake + cc) — proxy phase will skip" >&2
    }
    printf 'TIMING build:coop-proxy-remote %ds\n' "$((SECONDS - build_started))"
fi

# Build the remote command as an array, then printf %q to safely quote for ssh.
# ssh doesn't forward arbitrary env vars, so pass opt-in flags explicitly.
REMOTE_CMD=()
if [[ "$FULL" == "1" ]]; then
    REMOTE_CMD+=("TEST_FULL=1")
fi
if [[ "$REQUIRE_PROXY" == 1 ]]; then
    REMOTE_CMD+=("COOP_TEST_REQUIRE_PROXY=1")
fi
if [[ -n "${COOP_TEST_DESTRUCTIVE:-}" ]]; then
    REMOTE_CMD+=("COOP_TEST_DESTRUCTIVE=$COOP_TEST_DESTRUCTIVE")
fi
REMOTE_CMD+=("$REMOTE_DIR/integration.sh" --binary "$REMOTE_DIR/coop"
    "${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}")

echo "Running tests on $REMOTE_HOST..."
echo ""
# shellcheck disable=SC2029 # client-side expansion is intentional (printf %q handles quoting)
ssh -- "$REMOTE_HOST" "$(printf '%q ' "${REMOTE_CMD[@]}")"
