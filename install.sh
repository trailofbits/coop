#!/usr/bin/env bash
set -euo pipefail

# Installer for coop — downloads a prebuilt binary from GitHub Releases.
#
# Usage:
#   ./install.sh                          # latest version, uses gh or GITHUB_TOKEN
#   VERSION=v0.2.1 ./install.sh           # specific version
#   INSTALL_DIR=/usr/local/bin ./install.sh

REPO="trailofbits/coop"
BINARY="coop"
BUNDLE="attestations.jsonl"
SIGNER_WORKFLOW=".github/workflows/release.yml"
INSTALL_DIR="${INSTALL_DIR:-${HOME}/.local/bin}"

# --- helpers ----------------------------------------------------------------

die() { printf 'Error: %s\n' "$1" >&2; exit 1; }

info() { printf '  %s\n' "$1"; }

# Failure commentary belongs on the same stream as the `gh` output it explains
# and the `die` that follows it, so a redirected `curl … | bash` keeps the whole
# report together and in order.
warn() { printf '  %s\n' "$1" >&2; }

need() {
    command -v "$1" > /dev/null 2>&1 || die "'$1' is required but not found"
}

has() {
    command -v "$1" > /dev/null 2>&1
}

detect_platform() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)  OS="linux" ;;
        Darwin) OS="darwin" ;;
        *)      die "Unsupported OS: $os" ;;
    esac

    case "$arch" in
        x86_64|amd64)  ARCH="x86_64" ;;
        aarch64|arm64) ARCH="aarch64" ;;
        *)             die "Unsupported architecture: $arch" ;;
    esac
}

target_triple() {
    case "${OS}-${ARCH}" in
        linux-x86_64)   echo "x86_64-unknown-linux-musl" ;;
        linux-aarch64)  echo "aarch64-unknown-linux-musl" ;;
        darwin-aarch64) echo "aarch64-apple-darwin" ;;
        *)              die "No prebuilt binary for ${OS}-${ARCH}" ;;
    esac
}

latest_version() {
    local body
    if has gh && body="$(gh release view --repo "$REPO" --json tagName -q .tagName 2>/dev/null)"; then
        printf '%s\n' "$body"
        return
    fi
    local url="https://api.github.com/repos/${REPO}/releases/latest"
    if [ -n "${GITHUB_TOKEN:-}" ] && body="$(
        printf 'Authorization: token %s\n' "${GITHUB_TOKEN}" | curl --disable -fsSL -H @- "$url"
    )"; then
        printf '%s\n' "$body" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p'
        return
    fi
    curl --disable -fsSL "$url" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p'
}

# Retry failed authenticated transfers anonymously. Verification is never retried.
download_asset() {
    local filename="$1" dest="$2"
    if has gh; then
        info "Downloading ${filename} (via gh)..."
        if gh release download --repo "$REPO" --pattern "$filename" --dir "$(dirname "$dest")" -- "$VERSION" 2>/dev/null; then
            return
        fi
        warn "gh download failed; trying curl."
        rm -f "$dest"
    fi
    local url="https://github.com/${REPO}/releases/download/${VERSION}/${filename}"
    if [ -n "${GITHUB_TOKEN:-}" ]; then
        if printf 'Authorization: token %s\n' "${GITHUB_TOKEN}" \
            | curl --disable -fsSL -H @- -o "$dest" "$url"; then
            return
        fi
        warn "Authenticated curl download failed; retrying anonymously."
        rm -f "$dest"
    fi
    curl --disable -fsSL -o "$dest" "$url"
}

# Fetch the release's provenance bundle with no credential attached.
#
# Unlike download_asset, this never attempts authenticated access. Both the
# published bundle and the public attestations API are readable anonymously.
download_bundle() {
    local dest="$1"
    curl --disable -fsSL -o "$dest" \
        "https://github.com/${REPO}/releases/download/${VERSION}/${BUNDLE}"
}

verify_checksum() {
    local file="$1" expected="$2"
    local actual
    if command -v sha256sum > /dev/null 2>&1; then
        actual="$(sha256sum "$file" | cut -d' ' -f1)"
    elif command -v shasum > /dev/null 2>&1; then
        actual="$(shasum -a 256 "$file" | cut -d' ' -f1)"
    else
        info "Warning: no sha256sum or shasum found, skipping checksum verification"
        return 0
    fi

    if [ "$actual" != "$expected" ]; then
        die "Checksum mismatch for $(basename "$file"): expected $expected, got $actual"
    fi
    info "SHA-256 matches the published checksum."
}

verify_attestation() {
    local file="$1" digest="$2"
    local signer_pin=(
        --cert-identity "https://github.com/${REPO}/${SIGNER_WORKFLOW}@refs/tags/${VERSION}"
        --source-ref "refs/tags/${VERSION}"
        --deny-self-hosted-runners
    )
    if ! has gh; then
        info "Note: \`gh\` not installed — skipped cryptographic attestation verification."
        info "For Sigstore verification, install \`gh\` (https://cli.github.com) and re-run, or"
        info "verify manually: \`gh attestation verify <tarball> --repo ${REPO} \\"
        info "  --cert-identity https://github.com/${REPO}/${SIGNER_WORKFLOW}@refs/tags/${VERSION} \\"
        info "  --source-ref refs/tags/${VERSION} --deny-self-hosted-runners \\"
        info "  --bundle ${BUNDLE}\` against the ${BUNDLE} asset from the same release."
        return 0
    fi

    info "Verifying attestation..."
    # Prefer the bundle published with the release: without --bundle, `gh`
    # refuses to run unauthenticated and then attaches its stored token to the
    # attestations API call, so a token with no SSO session for the org 403s on
    # data that is anonymously readable. See the `coop update` trust chain in
    # docs/trust-model.md for what each transport does and does not pin.
    #
    # The probe is silenced because a missing bundle is expected on older
    # releases, so curl's bare "404" would read as a hard error — which means
    # it cannot tell "not published" from a failed download. The message below
    # says so rather than picking one. An empty file is rejected here too: `gh`
    # before 2.56.0 reports success on an empty bundle, having verified nothing.
    if download_bundle "${TMPDIR}/${BUNDLE}" > /dev/null 2>&1 \
        && [ -s "${TMPDIR}/${BUNDLE}" ]; then
        # Not retried through the API. A digest mismatch — a tampered tarball
        # published with a matching SHA256SUMS — is caught here and nowhere
        # else in this script, and a bundle that downloaded but will not verify
        # is equally a broken download or a `gh` that cannot read it. Switching
        # transports would mask all three.
        gh attestation verify "$file" --repo "$REPO" "${signer_pin[@]}" --bundle "${TMPDIR}/${BUNDLE}" \
            || die "Attestation verification failed for $(basename "$file") — refusing to install"
        info "Attestation verified against ${BUNDLE} — no attestations-API call, no credential."
        return 0
    fi

    info "Could not use ${BUNDLE} for ${VERSION} (not published, download failed, or empty)."
    if has jq; then
        info "Fetching attestations anonymously by SHA-256 digest..."
        # Validate all entries before emitting JSONL; an empty bundle is unsafe
        # with older gh versions that accept it without verification.
        if curl --disable -fsSL -H "X-GitHub-Api-Version: 2022-11-28" \
            -o "${TMPDIR}/attestations-api.json" \
            "https://api.github.com/repos/${REPO}/attestations/sha256:${digest}?per_page=100"; then
            if ! jq -ce '
                .attestations
                | if type == "array" and length > 0 then . else error("no attestations") end
                | if all(.[]; (.bundle | type == "object" and length > 0))
                  then .[].bundle else error("invalid attestation bundle") end
            ' "${TMPDIR}/attestations-api.json" > "${TMPDIR}/api-${BUNDLE}"; then
                die "Unusable anonymous attestations response — refusing to install"
            fi
            gh attestation verify "$file" --repo "$REPO" "${signer_pin[@]}" --bundle "${TMPDIR}/api-${BUNDLE}" \
                || die "Attestation verification failed for $(basename "$file") — refusing to install"
            return 0
        fi
        warn "Anonymous attestation API request failed; trying authenticated gh verification."
    else
        warn "Install jq to fetch legacy attestations without GitHub credentials."
    fi
    info "Verifying through gh's GitHub API transport instead."
    local out
    if out="$(gh attestation verify "$file" --repo "$REPO" "${signer_pin[@]}" 2>&1)"; then
        info "Attestation verified through the GitHub API."
        return 0
    fi
    printf '%s\n' "$out" >&2
    # This path also fails on a network error, a gh too old for the command, or
    # a genuine provenance mismatch, so only explain the credential requirement
    # when gh actually reported one of its symptoms.
    case "$out" in
        *403* | *SAML* | *"gh auth login"*)
            warn "Verification used the GitHub API because ${BUNDLE} was unavailable for"
            warn "${VERSION}, and without \`--bundle\` \`gh\` requires a credential authorized"
            warn "for the org. Confirm ${BUNDLE} is on the release page; a release that"
            warn "publishes it needs no credential to verify."
            ;;
    esac
    die "Attestation verification failed for $(basename "$file") — refusing to install"
}

# --- main -------------------------------------------------------------------

need curl
detect_platform

VERSION="${VERSION:-$(latest_version)}"
[ -n "$VERSION" ] || die "Could not determine latest version. Set VERSION= explicitly."

TRIPLE="$(target_triple)"
TARBALL="${BINARY}-${VERSION}-${TRIPLE}.tar.gz"

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

printf 'Installing %s %s (%s)\n' "$BINARY" "$VERSION" "$TRIPLE"

download_asset "$TARBALL" "${TMPDIR}/${TARBALL}"
download_asset "SHA256SUMS" "${TMPDIR}/SHA256SUMS"

info "Verifying checksum..."
EXPECTED="$(awk -v archive="$TARBALL" 'NF == 2 && ($2 == archive || $2 == "*" archive) { print $1 }' "${TMPDIR}/SHA256SUMS")"
[ -n "$EXPECTED" ] || die "Tarball ${TARBALL} not found in SHA256SUMS"
[[ "$EXPECTED" =~ ^[[:xdigit:]]{64}$ ]] || die "Invalid or duplicate checksum for ${TARBALL}"
verify_checksum "${TMPDIR}/${TARBALL}" "$EXPECTED"

verify_attestation "${TMPDIR}/${TARBALL}" "$EXPECTED"

info "Extracting..."
tar -xzf "${TMPDIR}/${TARBALL}" -C "${TMPDIR}"

info "Installing to ${INSTALL_DIR}..."
mkdir -p -- "$INSTALL_DIR"
EXTRACTED_DIR="${TMPDIR}/${BINARY}-${VERSION}-${TRIPLE}"
EXTRACTED="${EXTRACTED_DIR}/${BINARY}"
[ -f "$EXTRACTED" ] || die "Binary not found in tarball"
mv -- "$EXTRACTED" "${INSTALL_DIR}/${BINARY}"
chmod -- +x "${INSTALL_DIR}/${BINARY}"

# coop-proxy (issue #411) ships in the same tarball and must land next to
# coop — the CLI locates it via its own directory. Present from the version
# that introduced it; tolerate its absence when installing older releases.
PROXY_EXTRACTED="${EXTRACTED_DIR}/${BINARY}-proxy"
if [ -f "$PROXY_EXTRACTED" ]; then
    mv -- "$PROXY_EXTRACTED" "${INSTALL_DIR}/${BINARY}-proxy"
    chmod -- +x "${INSTALL_DIR}/${BINARY}-proxy"
fi

printf '\n  %s %s installed to %s/%s\n' "$BINARY" "$VERSION" "$INSTALL_DIR" "$BINARY"

# Check if INSTALL_DIR is on PATH
case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        printf '\nAdd %s to your PATH:\n' "$INSTALL_DIR"
        # shellcheck disable=SC2016
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
        ;;
esac
