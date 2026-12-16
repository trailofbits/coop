#!/usr/bin/env bash
set -euo pipefail

# Release preflight for coop.
#
# Run the release checks before tagging:
#   - committed Cargo.lock resolution and Cargo.toml / Cargo.lock /
#     CHANGELOG / git-tag version agreement
#   - release builds of all three target binaries (CI builds only the native
#     target; a cross-compile break otherwise first surfaces on the tag, which
#     burns the version under immutable releases)
#   - formal verification (kani), and opt-in mutation testing and fuzzing
#   - the cross-platform VM integration suite on Firecracker and Lima
#
# The full integration suite runs on THIS machine (one platform) plus one
# remote host you specify for the other platform.
#
# Usage:
#   ./scripts/preflight-release.sh [options]
#
# Options:
#   --remote USER@HOST   Run the full integration suite on this remote host (the
#                        other platform). Local always runs too. If omitted and
#                        running interactively, you are prompted for it.
#   --mutants            Run mutation testing on lines changed since the last tag.
#   --fuzz               Build and briefly run every fuzz target (needs nightly).
#   --install-targets    rustup target add any missing release targets (the
#                        cross-linker tools must already be installed).
#   --quick              Skip full VM integration. --mutants and --fuzz still run
#                        when explicitly requested.
#   -h, --help           Show this help.
#
# Environment:
#   FUZZ_SECONDS   Per-target fuzz budget when --fuzz is set (default 30).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$PROJECT_DIR"

REMOTE=""
RUN_MUTANTS=0
RUN_FUZZ=0
RUN_INSTALL_TARGETS=0
QUICK=0

usage() {
  sed -n '/^# Release preflight/,/^# *FUZZ_SECONDS/p' "${BASH_SOURCE[0]}" |
    sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --remote) REMOTE="$2"; shift 2 ;;
    --mutants) RUN_MUTANTS=1; shift ;;
    --fuzz) RUN_FUZZ=1; shift ;;
    --install-targets) RUN_INSTALL_TARGETS=1; shift ;;
    --quick) QUICK=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

FAILURES=()
WARNINGS=()

section() { printf '\n========== %s ==========\n' "$1"; }
warn() {
  printf 'WARN: %s\n' "$1"
  WARNINGS+=("$1")
}
have() { command -v "$1" >/dev/null 2>&1; }

# step "Name" cmd args... — runs cmd, records a failure on non-zero exit but
# keeps going so one preflight run reports every problem.
step() {
  local name="$1"
  shift
  section "$name"
  if "$@"; then
    printf 'PASS: %s\n' "$name"
  else
    printf 'FAIL: %s\n' "$name"
    FAILURES+=("$name")
  fi
}

cargo_toml_version() {
  awk -F'"' '/^\[workspace\.package\]$/{p=1; next} /^\[/{p=0} p && /^version *=/{print $2; exit}' Cargo.toml
}

check_worktree() {
  local dirty=0
  if ! git diff --quiet || ! git diff --cached --quiet; then
    printf 'Tracked changes are uncommitted:\n'
    git status --short --untracked-files=no
    dirty=1
  fi
  if [[ -n "$(git ls-files --others --exclude-standard)" ]]; then
    warn "Untracked files present — confirm they are not meant for the release"
  fi
  return "$dirty"
}

check_lockfile() {
  cargo metadata --locked --format-version 1 >/dev/null
}

check_versions() {
  local v tag lockv package
  v="$(cargo_toml_version)"
  if [[ -z "$v" ]]; then
    echo "Could not read version from Cargo.toml" >&2
    return 1
  fi
  tag="v$v"
  printf 'Cargo.toml version: %s  (release tag: %s)\n' "$v" "$tag"

  for package in coop coop-proxy; do
    lockv="$(awk -v package="$package" '$0 == "name = \"" package "\"" {getline; gsub(/version = \"|\"/, ""); print; exit}' Cargo.lock)"
    if [[ "$lockv" != "$v" ]]; then
      printf 'Cargo.lock %s version (%s) != workspace version (%s) — run cargo build --workspace to refresh the lockfile\n' "$package" "$lockv" "$v"
      return 1
    fi
  done

  # release.yml extracts notes with an exact whole-line match ($0 == "## vX.Y.Z"),
  # so the header must match exactly — a trailing date would pass a looser check
  # here yet make the release run find no notes. Mirror that exact-match.
  if ! grep -qxF "## $tag" CHANGELOG.md; then
    printf 'CHANGELOG.md has no exact "## %s" header — promote "## Unreleased" (header must be exactly "## %s", no trailing text)\n' "$tag" "$tag"
    return 1
  fi

  # The release workflow requires its extracted notes file to be nonempty.
  if ! awk -v heading="## $tag" '
    $0 == heading { found=1; next }
    found && /^## / { exit }
    found { notes=1; exit }
    END { exit !notes }
  ' CHANGELOG.md; then
    printf 'No release notes for %s in CHANGELOG.md\n' "$tag"
    return 1
  fi

  if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    printf 'Tag %s already exists — bump the version in Cargo.toml first\n' "$tag"
    return 1
  fi

  printf 'Version sources agree; tag %s is free.\n' "$tag"
}

run_deny() {
  if ! have cargo-deny; then
    warn "cargo-deny not installed — supply-chain check skipped (CI still runs it; cargo install cargo-deny --locked)"
    return 0
  fi
  cargo deny --workspace check
}

run_bridge_isolation() {
  if [[ "$(uname -s)" != Linux ]]; then
    warn "Bridge isolation requires Linux — run tests/integration-network.sh on a Linux host before tagging"
    return 0
  fi
  ./tests/integration-network.sh
}

run_proxy_forward() {
  if [[ "$(uname -s)" != Linux ]]; then
    warn "Proxy reverse forwarding requires Linux — run tests/integration-proxy-forward.sh on a Linux host before tagging"
    return 0
  fi
  ./tests/integration-proxy-forward.sh
}

run_taplo() {
  if ! have taplo; then
    warn "taplo not installed — TOML formatting skipped (CI still runs it; use scripts/install-dev-tools.sh)"
    return 0
  fi
  taplo format --check
}

run_zizmor() {
  if ! have zizmor; then
    warn "zizmor not installed — workflow audit skipped (CI still runs it; pipx install zizmor)"
    return 0
  fi
  zizmor .github/workflows/
}

run_kani() {
  if ! have cargo-kani; then
    warn "kani not installed — formal-verification proofs skipped (cargo install kani-verifier --version =0.67.0 --locked && cargo kani setup)"
    return 0
  fi
  cargo kani --workspace
}

run_mutants() {
  if ! have cargo-mutants; then
    warn "cargo-mutants not installed — mutation testing skipped (cargo install cargo-mutants --locked)"
    return 0
  fi
  local lasttag
  lasttag="$(git describe --tags --abbrev=0 2>/dev/null || true)"
  if [[ -n "$lasttag" ]]; then
    printf 'Mutating src/*.rs lines changed since %s\n' "$lasttag"
    (
      diff_file="$(mktemp)" || exit 1
      trap 'rm -f -- "$diff_file"' EXIT
      git diff "refs/tags/$lasttag" -- 'src/*.rs' >"$diff_file" || exit 1
      cargo mutants --in-diff "$diff_file" -- --lib
    )
  else
    printf 'No prior tag found; mutating the logic-dense modules\n'
    cargo mutants \
      -f src/config.rs \
      -f src/workspace.rs \
      -f src/guest_env_state.rs \
      -f src/github_repo.rs \
      -f src/github_pat.rs \
      -f src/secret_store.rs \
      -f src/fs_util.rs \
      -- --lib
  fi
}

run_fuzz() {
  if ! have cargo-fuzz; then
    warn "cargo-fuzz not installed — fuzzing skipped (cargo install cargo-fuzz --locked)"
    return 0
  fi
  cargo +nightly fuzz build || return 1
  local target
  for target in parse_repo_slug config_load; do
    cargo +nightly fuzz run "$target" -- -max_total_time="${FUZZ_SECONDS:-30}" || return 1
  done
}

# Release-build targets, matching the matrix in .github/workflows/release.yml.
RELEASE_TARGETS=(aarch64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl)

# A Rust std target is not enough to build coop-proxy: aws-lc-sys also invokes
# a C compiler, and Cargo needs a linker for the target. Prefer explicit
# target-scoped overrides, then fill both variables from the cross compiler
# named in .cargo/config.toml when it is available. Never fall back to the host
# compiler: that can make a macOS preflight reach Apple ld with Linux flags.
configure_musl_toolchain() {
  local target="$1" cc_var linker_var default_compiler native_compiler=""
  local detected_compiler="" priority_cc_var priority_cc cc linker invalid=0
  local priority_cc_set=0
  case "$target" in
    x86_64-unknown-linux-musl)
      cc_var=CC_x86_64_unknown_linux_musl
      linker_var=CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER
      default_compiler=x86_64-linux-musl-gcc
      ;;
    aarch64-unknown-linux-musl)
      cc_var=CC_aarch64_unknown_linux_musl
      linker_var=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER
      default_compiler=aarch64-linux-musl-gcc
      ;;
    *) return 0 ;;
  esac

  if [[ "$(uname -s)" == Linux ]]; then
    case "$target:$(uname -m)" in
      x86_64-unknown-linux-musl:x86_64 | aarch64-unknown-linux-musl:aarch64 | aarch64-unknown-linux-musl:arm64)
        native_compiler=musl-gcc
        ;;
    esac
  fi

  if have "$default_compiler"; then
    detected_compiler="$default_compiler"
  elif [[ -n "$native_compiler" ]] && have "$native_compiler"; then
    detected_compiler="$native_compiler"
  fi

  # cc-rs checks CC_<target> before the shell-friendly underscore form.
  # Validate that effective override when a parent process supplied it.
  priority_cc_var="CC_$target"
  if priority_cc="$(printenv "$priority_cc_var" 2>/dev/null)"; then
    priority_cc_set=1
    cc_var="$priority_cc_var"
    cc="$priority_cc"
  else
    cc="${!cc_var:-}"
  fi
  linker="${!linker_var:-}"
  if [[ "$priority_cc_set" == 0 && -z "$cc" && -n "$detected_compiler" ]]; then
    cc="$detected_compiler"
    export "$cc_var=$cc"
  fi
  if [[ -z "$linker" && -n "$detected_compiler" ]]; then
    linker="$detected_compiler"
    export "$linker_var=$linker"
  fi

  if [[ -z "$cc" ]]; then
    printf '%s C compiler is not configured. Install %s or set %s to an executable for that target.\n' \
      "$target" "$default_compiler" "$cc_var"
    [[ -z "$native_compiler" ]] || printf 'On native Linux, %s is also supported.\n' "$native_compiler"
    invalid=1
  elif ! have "$cc"; then
    printf '%s=%s does not name an executable on PATH. Install %s or set %s to the correct executable.\n' \
      "$cc_var" "$cc" "$default_compiler" "$cc_var"
    invalid=1
  fi

  if [[ -z "$linker" ]]; then
    printf '%s linker is not configured. Install %s or set %s to an executable for that target.\n' \
      "$target" "$default_compiler" "$linker_var"
    [[ -z "$native_compiler" ]] || printf 'On native Linux, %s is also supported.\n' "$native_compiler"
    invalid=1
  elif ! have "$linker"; then
    printf '%s=%s does not name an executable on PATH. Install %s or set %s to the correct executable.\n' \
      "$linker_var" "$linker" "$default_compiler" "$linker_var"
    invalid=1
  fi

  if [[ "$invalid" == 0 ]]; then
    printf 'MUSL toolchain for %s: %s=%s, %s=%s\n' \
      "$target" "$cc_var" "$cc" "$linker_var" "$linker"
  fi
  return "$invalid"
}

# Report missing rustup targets and always explain how to install them.
# `rustup target add` installs only the std library — cross-LINKING also needs
# platform tools, so spell that out too. With --install-targets, run the
# install non-interactively; otherwise warn and continue (never block on stdin).
handle_missing_targets() {
  local targets=("$@")
  printf '\nMissing rustup targets for the release build: %s\n' "${targets[*]}"
  printf 'Install the standard libraries with:\n'
  printf '  rustup target add %s\n' "${targets[*]}"
  printf 'Building coop-proxy also needs cmake and a target C compiler/linker.\n'
  printf 'Release CI uses native runners with musl-gcc on Linux; see RELEASING.md.\n'
  if [[ "$RUN_INSTALL_TARGETS" == 1 ]]; then
    rustup target add "${targets[@]}" || warn "rustup target add failed for: ${targets[*]}"
  else
    warn "missing release targets won't be built locally: ${targets[*]} — re-run with --install-targets (plus the cross-linker tools above) to cover them."
  fi
}

# Build each release target whose toolchain is installed. CI only builds the
# native target, so a cross-compile break otherwise first surfaces on the tag —
# which, with immutable releases, burns the version.
build_release_targets() {
  if ! have rustup; then
    warn "rustup not found — release targets not built locally; release.yml builds them on the tag (a failure there burns the version)."
    return 0
  fi
  local installed target built=0 missing=() toolchain_invalid=0
  installed="$(rustup target list --installed 2>/dev/null || true)"
  for target in "${RELEASE_TARGETS[@]}"; do
    grep -qx "$target" <<<"$installed" || missing+=("$target")
  done
  if ((${#missing[@]})); then
    handle_missing_targets "${missing[@]}"
    installed="$(rustup target list --installed 2>/dev/null || true)"
  fi
  for target in "${RELEASE_TARGETS[@]}"; do
    if grep -qx "$target" <<<"$installed"; then
      configure_musl_toolchain "$target" || toolchain_invalid=1
    fi
  done
  if [[ "$toolchain_invalid" == 1 ]]; then
    printf 'Release target builds were not started because the installed MUSL targets are not fully configured.\n'
    return 1
  fi
  for target in "${RELEASE_TARGETS[@]}"; do
    if grep -qx "$target" <<<"$installed"; then
      printf 'Building %s...\n' "$target"
      cargo build --release --workspace --target "$target" || return 1
      built=$((built + 1))
    else
      warn "release target $target not built locally (toolchain absent) — release.yml builds it on the tag, uncaught here."
    fi
  done
  if [[ "$built" -eq 0 ]]; then
    warn "no release targets built locally — cross-compile breakage won't surface until the tag is pushed. Build each target on a matching host or configure its C compiler and linker (see RELEASING.md)."
  fi
  return 0
}

prompt_for_remote() {
  if [[ -n "$REMOTE" || "$QUICK" == 1 ]]; then
    return
  fi
  if [[ ! -t 0 ]]; then
    warn "No --remote host and not a TTY — the other platform's integration suite is NOT run. Pass --remote user@host, or run ./tests/run-integration.sh --remote user@host yourself."
    return
  fi
  printf '\nThe full suite runs here (this platform). Enter a remote user@host for\n'
  printf 'the other platform (Firecracker on Linux, Lima on macOS), blank to skip: '
  local line
  read -r line || true
  REMOTE="$line"
}

# ── Run ──────────────────────────────────────────────────────────

step "Working tree clean" check_worktree
section "Cargo.lock consistency"
if check_lockfile; then
  printf 'PASS: Cargo.lock consistency\n'
else
  printf 'FAIL: Cargo.lock consistency — refresh and commit Cargo.lock before preflight.\n'
  exit 1
fi
step "Version consistency" check_versions
step "Format (cargo fmt --check)" cargo fmt -- --check
step "Clippy" cargo clippy --workspace --all-targets --all-features -- -D warnings
step "Unit tests" cargo test --workspace
step "Release target builds" build_release_targets
step "Supply chain (cargo deny)" run_deny
step "Workflow audit (zizmor)" run_zizmor
step "TOML formatting" run_taplo
step "Integration probe regression tests" python3 tests/test-integration-probes.py
step "Release preflight regression tests" python3 tests/test-preflight-release.py
step "Integration — bridge isolation" run_bridge_isolation
step "Integration — proxy reverse forwarding" run_proxy_forward
step "Integration — installer provenance" ./tests/integration-install.sh
step "Integration — update/uninstall policies and release smoke" ./tests/run-policy-integration.sh
step "Formal verification (kani)" run_kani

if [[ "$RUN_MUTANTS" == 1 ]]; then
  step "Mutation testing" run_mutants
elif [[ "$QUICK" != 1 ]]; then
  warn "Mutation testing not run — pass --mutants if this release touches logic/parsing modules"
fi

if [[ "$RUN_FUZZ" == 1 ]]; then
  step "Fuzzing" run_fuzz
elif [[ "$QUICK" != 1 ]]; then
  warn "Fuzzing not run — pass --fuzz if this release touches parsers of user-editable input"
fi

if [[ "$QUICK" == 1 ]]; then
  warn "--quick: full cross-platform integration suite skipped"
else
  prompt_for_remote
  step "Full integration (local host)" ./tests/run-integration.sh --full --require-proxy
  if [[ -n "$REMOTE" ]]; then
    step "Full integration ($REMOTE)" ./tests/run-integration.sh --remote "$REMOTE" --full --require-proxy
  else
    warn "No remote host given — only the local platform's integration suite ran; the other platform was not covered."
  fi
fi

# ── Summary ──────────────────────────────────────────────────────

section "Summary"
if [[ ${#WARNINGS[@]} -gt 0 ]]; then
  printf 'Warnings (%d):\n' "${#WARNINGS[@]}"
  printf '  - %s\n' "${WARNINGS[@]}"
fi
if [[ ${#FAILURES[@]} -gt 0 ]]; then
  printf '\nFailed checks (%d):\n' "${#FAILURES[@]}"
  printf '  - %s\n' "${FAILURES[@]}"
  printf '\nPreflight FAILED — do not tag the release.\n'
  exit 1
fi
version="$(cargo_toml_version)"
if [[ ${#WARNINGS[@]} -gt 0 ]]; then
  printf 'Completed checks passed for v%s; resolve the warnings and unrun gates before tagging.\n' "$version"
  exit 0
fi
printf 'All required checks passed for v%s.\n' "$version"
printf 'Next: tag v%s on the merge commit and push to trigger release.yml.\n' "$version"
