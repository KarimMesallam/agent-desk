#!/usr/bin/env bash
set -euo pipefail

REPO_SLUG="${AGENT_DESK_REPO:-KarimMesallam/agent-desk}"
INSTALL_DIR="${AGENT_DESK_HOME:-$HOME/.local/share/agent-desk}"
BIN_DIR="${AGENT_DESK_BIN_DIR:-$HOME/.local/bin}"
VERSION="${AGENT_DESK_VERSION:-latest}"

need() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "agent-desk install: missing required command '$1'" >&2
        exit 1
    fi
}

need tmux
need python3

LOCAL_ROOT=""
if [[ -n "${BASH_SOURCE[0]:-}" ]]; then
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    LOCAL_ROOT="$(cd "$SCRIPT_DIR/.." 2>/dev/null && pwd || true)"
fi

link_bins() {
    local src_bin="$1"
    mkdir -p "$BIN_DIR"
    for name in desk desk-ui desk-mcp desk-stop desk-ask desk-agy-hook; do
        if [[ -f "$src_bin/$name" ]]; then
            chmod 755 "$src_bin/$name"
            ln -sfn "$src_bin/$name" "$BIN_DIR/$name"
        fi
    done
}

if [[ -n "$LOCAL_ROOT" && -f "$LOCAL_ROOT/bin/desk" && -f "$LOCAL_ROOT/container/Cargo.toml" ]]; then
    echo "Installing agent-desk from local checkout: $LOCAL_ROOT"
    if [[ ! -x "$LOCAL_ROOT/bin/desk-ui" ]] || [[ "${AGENT_DESK_REBUILD:-0}" == "1" ]]; then
        need cargo
        "$LOCAL_ROOT/scripts/build-ui.sh"
    fi
    link_bins "$LOCAL_ROOT/bin"
else
    need curl
    need tar
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    arch="$(uname -m)"
    case "$arch" in
        x86_64|amd64) arch="x86_64" ;;
        aarch64|arm64) arch="aarch64" ;;
        *)
            echo "agent-desk install: unsupported architecture '$arch'" >&2
            exit 1
            ;;
    esac
    case "$os" in
        linux) target="${arch}-unknown-linux-gnu" ;;
        darwin) target="${arch}-apple-darwin" ;;
        *)
            echo "agent-desk install: unsupported OS '$os'" >&2
            exit 1
            ;;
    esac

    asset="agent-desk-${target}.tar.gz"
    if [[ "$VERSION" == "latest" ]]; then
        url="https://github.com/${REPO_SLUG}/releases/latest/download/${asset}"
    else
        url="https://github.com/${REPO_SLUG}/releases/download/${VERSION}/${asset}"
    fi

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading ${url}..."
    if ! curl -fsSL "$url" -o "$tmp/$asset"; then
        echo "agent-desk install: failed to download prebuilt release (${url})." >&2
        echo "Build from source instead: git clone https://github.com/${REPO_SLUG}.git && cd agent-desk && ./scripts/install.sh" >&2
        exit 1
    fi
    mkdir -p "$INSTALL_DIR"
    rm -rf "${INSTALL_DIR:?}/bin" "${INSTALL_DIR:?}/tmux" "${INSTALL_DIR:?}/skills"
    tar -xzf "$tmp/$asset" -C "$INSTALL_DIR" --strip-components=1
    link_bins "$INSTALL_DIR/bin"
fi

echo ""
echo "Installed desk commands into: $BIN_DIR"
if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
    echo "Add $BIN_DIR to your PATH (for example in ~/.bashrc or ~/.zshrc):"
    echo "  export PATH=\"$BIN_DIR:\$PATH\""
fi
echo ""
echo "Next step — register your first project and install the optional agent skill:"
echo "  desk init --project myapp ~/path/to/myapp"
echo "  desk ui"
