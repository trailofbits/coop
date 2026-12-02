#!/usr/bin/env bash
# Print the executable Cargo built, including when target or target-dir is configured.
set -euo pipefail
binary="${1:?expected a binary name}"
shift
cargo build --package "$binary" --bin "$binary" --message-format=json-render-diagnostics "$@" |
    python3 -c '
import json
import sys

name = sys.argv[1]
paths = [item["executable"] for item in map(json.loads, sys.stdin)
         if item.get("reason") == "compiler-artifact"
         and item["target"]["name"] == name and item.get("executable")]
if len(paths) != 1:
    sys.exit(f"Expected one {name} executable, found {paths!r}")
print(paths[0])
' "$binary"
