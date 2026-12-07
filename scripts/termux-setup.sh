#!/usr/bin/env bash
# Set up Agent Desk's Termux companion bridge on Android:
#   1. ~/bin/desk-bridge         — local 127.0.0.1:19876 daemon for 1-tap Chrome links + Alt+v screenshot pull
#   2. ~/bin/termux-file-editor  — Android "Share -> Termux" hook that uploads images to Desk's active stream
#
# Usage (inside Termux on Android):
#   bash termux-setup.sh <ssh-host>
# Example:
#   bash termux-setup.sh my-pc
set -euo pipefail

SSH_HOST="${1:-${DESK_SSH_HOST:-}}"
if [[ -z "$SSH_HOST" ]]; then
    echo "Usage: $0 <ssh-host-alias-or-tailscale-host>" >&2
    exit 2
fi

mkdir -p "$HOME/bin"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "$SCRIPT_DIR/termux-bridge.py" ]]; then
    cp "$SCRIPT_DIR/termux-bridge.py" "$HOME/bin/desk-bridge"
else
    echo "Downloading termux-bridge.py from GitHub..."
    curl -fsSL "https://raw.githubusercontent.com/KarimMesallam/agent-desk/main/scripts/termux-bridge.py" \
        -o "$HOME/bin/desk-bridge"
fi
chmod 755 "$HOME/bin/desk-bridge"

cat > "$HOME/bin/termux-file-editor" <<EOF
#!/usr/bin/env bash
# Android "Share -> Termux" hook: upload shared screenshot/file to Desk over SSH
# and bracketed-paste its Linux path into the currently active Desk stream.
set -euo pipefail

SRC="\${1:-}"
HOST="\${DESK_SSH_HOST:-$SSH_HOST}"
if [[ -z "\$SRC" || ! -f "\$SRC" ]]; then
    echo "No file provided." >&2
    exit 1
fi

BASE="\$(printf %s "\$(basename "\$SRC")" | tr -c 'A-Za-z0-9._-' '_')"
REMOTE="/tmp/desk-uploads/\$(date +%s)-\${BASE}"

ssh "\$HOST" "mkdir -p /tmp/desk-uploads"
scp -q "\$SRC" "\${HOST}:\${REMOTE}"
ssh "\$HOST" "desk paste \"\${REMOTE} \""

if command -v termux-toast >/dev/null 2>&1; then
    termux-toast "Sent to Desk: \${BASE}"
fi
echo "Sent to Desk: \${REMOTE}"
EOF
chmod 755 "$HOME/bin/termux-file-editor"

if [[ ! -d "$HOME/storage" ]] && command -v termux-setup-storage >/dev/null 2>&1; then
    echo "Granting Termux storage permission so Alt+v can read Android Screenshots..."
    termux-setup-storage || true
fi

cat <<EOF

Done! Installed:
  - ~/bin/desk-bridge
  - ~/bin/termux-file-editor  (Android Share -> Termux -> active Desk stream)

Next steps on Termux:
  1. Add this to ~/.ssh/config:
       Host $SSH_HOST
           RemoteForward 19876 127.0.0.1:19876

  2. Start the bridge (or add to ~/.bashrc):
       pgrep -f desk-bridge >/dev/null || (nohup python3 ~/bin/desk-bridge >/dev/null 2>&1 &)

  3. SSH into your PC and run Desk:
       - Tap any link in Desk -> opens directly in Android Chrome (localhost rewritten to Tailscale IP)
       - Press Alt+v (or Ctrl+Space v) -> pulls your latest Android screenshot into the active agent prompt
       - Or from any Android app: Share -> Termux -> pastes the image path into your active Desk stream
EOF
