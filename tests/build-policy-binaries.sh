#!/usr/bin/env bash
set -euo pipefail

# Build once into a fresh artifact directory, before consumers isolate HOME.
# Usage: build-policy-binaries.sh OUTPUT_DIR [test-source homebrew official dev release-smoke]
# With no variants specified, build the four updater policy variants.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
OUTPUT_DIR="${1:?usage: build-policy-binaries.sh OUTPUT_DIR [VARIANT ...]}"
shift
mkdir "$OUTPUT_DIR"
OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
if [[ $# -eq 0 ]]; then
    set -- test-source homebrew official dev
fi

cd "$PROJECT_DIR"
for variant in "$@"; do
    # Policy provenance and Cargo optimization are independent axes.
    unset COOP_PACKAGE_MANAGER
    profile=dev
    case "$variant" in
        test-source) kind="test"; profile=release ;;
        homebrew) kind="test"; export COOP_PACKAGE_MANAGER=homebrew ;;
        official) kind=release ;;
        dev) kind=dev ;;
        release-smoke) kind=release; profile=release ;;
        *) echo "Unknown policy variant: $variant" >&2; exit 2 ;;
    esac
    echo "==> Building $variant binary (Cargo profile: $profile)..."
    built=$(COOP_FORCE_BUILD_KIND="$kind" bash "$SCRIPT_DIR/build-binary.sh" coop --locked --quiet --profile "$profile")
    (set -C; cat "$built" > "$OUTPUT_DIR/coop-$variant")
    chmod 0555 "$OUTPUT_DIR/coop-$variant"
done
