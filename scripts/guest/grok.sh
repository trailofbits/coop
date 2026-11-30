# Scope the cleanup trap to this installer when provisioning snippets are joined.
(
    set -euo pipefail
    : "${GUEST_USER:?GUEST_USER must be set by the orchestrator}"

    if [ -x "/home/${GUEST_USER}/.grok/bin/grok" ]; then
        echo '  [guest] Grok Build CLI already installed, skipping.'
        exit 0
    fi

    echo '  [guest] Installing Grok Build CLI...'
    INSTALLER=$(mktemp)
    trap 'rm -f "$INSTALLER"' EXIT
    chmod 644 "$INSTALLER"
    curl -fsSL --retry 3 --retry-all-errors -o "$INSTALLER" https://x.ai/cli/install.sh

    su - "${GUEST_USER}" -c "bash '$INSTALLER'" </dev/null
    if [ ! -x "/home/${GUEST_USER}/.grok/bin/grok" ]; then
        echo "  [guest] ERROR: Grok Build installer finished but" \
             "/home/${GUEST_USER}/.grok/bin/grok is missing." >&2
        exit 1
    fi
)
