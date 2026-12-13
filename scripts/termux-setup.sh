#!/usr/bin/env bash
# Set up Agent Desk's Termux companion bridge on Android:
#   1. ~/bin/desk-bridge         — local 127.0.0.1:19876 daemon for 1-tap Chrome links + Alt+v screenshot pull
#   2. ~/bin/termux-file-editor  — Android "Share -> Termux" hook that uploads images to an explicitly selected Desk stream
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

umask 077
mkdir -p "$HOME/bin" "$HOME/.config/desk"
token="$HOME/.config/desk/bridge-token"
if [[ ! -s "$token" ]]; then
    python3 -c 'import secrets; print(secrets.token_hex(32))' > "$token"
fi
chmod 600 "$token"
ssh "$SSH_HOST" 'set -eu
    umask 077
    dir="${DESK_HOME:-$HOME/.local/state/desk}"
    mkdir -p "$dir"
    dest="$dir/bridge-token"
    if test -s "$dest"; then
        cmp -s - "$dest" || { echo "Host already paired. Set a matching DESK_BRIDGE_TOKEN on both devices." >&2; exit 1; }
    else
        cat > "$dest"
    fi
    chmod 600 "$dest"' < "$token"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -f "$SCRIPT_DIR/termux-bridge.py" ]]; then
    cp "$SCRIPT_DIR/termux-bridge.py" "$HOME/bin/desk-bridge"
else
    echo "Downloading termux-bridge.py from GitHub..."
    curl -fsSL "https://raw.githubusercontent.com/KarimMesallam/agent-desk/main/scripts/termux-bridge.py" \
        -o "$HOME/bin/desk-bridge"
fi
chmod 755 "$HOME/bin/desk-bridge"

printf '#!/usr/bin/env bash\nDEFAULT_HOST=%q\n' "$SSH_HOST" > "$HOME/bin/termux-file-editor"
cat >> "$HOME/bin/termux-file-editor" <<'EOF'
set -euo pipefail
SRC="${1:-}"
HOST="${DESK_SSH_HOST:-$DEFAULT_HOST}"
STREAM="${DESK_SHARE_STREAM:-}"
if [[ ! -f "$SRC" || ! "$STREAM" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; then
    echo 'Choose a file and set DESK_SHARE_STREAM to project/stream before sharing.' >&2
    exit 1
fi
BASE="$(printf %s "$(basename "$SRC")" | tr -c 'A-Za-z0-9._-' '_')"
REMOTE=".local/state/desk/uploads/$(python3 -c 'import secrets; print(secrets.token_hex(12))')-${BASE}"
echo "Uploading $BASE to $STREAM on $HOST"
ssh "$HOST" "umask 077 && mkdir -p .local/state/desk/uploads && cat > '$REMOTE'" < "$SRC"
ssh "$HOST" "desk paste --stream='$STREAM' \"\$HOME/$REMOTE \""
echo "Sent $BASE to $STREAM"
EOF
chmod 755 "$HOME/bin/termux-file-editor"

if [[ ! -d "$HOME/storage" ]] && command -v termux-setup-storage >/dev/null 2>&1; then
    echo "Granting Termux storage permission so Alt+v can read Android Screenshots..."
    termux-setup-storage || true
fi

cat <<EOF

Done! Installed:
  - ~/bin/desk-bridge
  - ~/bin/termux-file-editor  (Android Share -> Termux -> requested Desk stream)

Next steps on Termux:
  1. Add this to ~/.ssh/config:
       Host $SSH_HOST
           RemoteForward 19876 127.0.0.1:19876
     (Using a second device like a tablet at the same time? Give it its own remote port:
           RemoteForward 19877 127.0.0.1:19876
           SetEnv LC_DESK_BRIDGE=http://127.0.0.1:19877)

  2. Start the bridge (or add to ~/.bashrc):
       pgrep -f desk-bridge >/dev/null || (nohup python3 ~/bin/desk-bridge >/dev/null 2>&1 &)

  3. Set DESK_SHARE_STREAM=project/stream in the Termux share environment.
  4. SSH into your PC and run Desk:
       - Tap any link in Desk -> opens directly in Android Chrome (localhost rewritten to Tailscale IP)
       - Press Alt+v (or Ctrl+Space v) -> pulls your latest Android screenshot into the active agent prompt
       - Or from any Android app: Share -> Termux -> pastes the image path into your requested Desk stream
EOF
