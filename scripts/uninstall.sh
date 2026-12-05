#!/usr/bin/env bash
set -euo pipefail

LOCAL_DESK=""
if [[ -n "${BASH_SOURCE[0]:-}" ]]; then
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    LOCAL_DESK="$SCRIPT_DIR/../bin/desk"
fi
INSTALL_DESK="${AGENT_DESK_HOME:-$HOME/.local/share/agent-desk}/bin/desk"

if [[ -n "$LOCAL_DESK" && -x "$LOCAL_DESK" ]]; then
    exec "$LOCAL_DESK" uninstall "$@"
elif [[ -x "$INSTALL_DESK" ]]; then
    exec "$INSTALL_DESK" uninstall "$@"
elif command -v desk >/dev/null 2>&1; then
    exec desk uninstall "$@"
else
    echo "agent-desk uninstall: could not find 'desk' executable." >&2
    exit 1
fi
