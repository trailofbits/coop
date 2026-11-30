# Scope the cleanup trap to this installer when provisioning snippets are joined.
(
    set -euo pipefail
    : "${GUEST_USER:?GUEST_USER must be set by the orchestrator}"

    if [ -x "/home/${GUEST_USER}/.local/bin/claude" ]; then
        echo '  [guest] Claude Code CLI already installed, skipping.'
        exit 0
    fi

    echo '  [guest] Installing Claude Code CLI...'
    INSTALLER=$(mktemp)
    trap 'rm -f "$INSTALLER"' EXIT
    chmod 644 "$INSTALLER"
    curl -fsSL --retry 3 --retry-all-errors -o "$INSTALLER" https://claude.ai/install.sh

    # Run from a file so installer prompts cannot consume the provisioning stream.
    su - "${GUEST_USER}" -c "bash '$INSTALLER'" </dev/null
)
