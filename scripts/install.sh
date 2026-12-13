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

check_links() {
    local name
    for name in desk desk-ui desk-mcp desk-stop desk-ask desk-agy-hook; do
        if [[ -e "$BIN_DIR/$name" || -L "$BIN_DIR/$name" ]]; then
            if [[ ! -L "$BIN_DIR/$name" || "$(readlink "$BIN_DIR/$name")" != "$1/$name" ]]; then
                echo "Refusing to replace existing command $BIN_DIR/$name" >&2
                echo "Check the existing install first, or set AGENT_DESK_BIN_DIR to a different bin directory." >&2
                exit 1
            fi
        fi
    done
}

link_bins() {
    local src_bin="$1"
    mkdir -p "$BIN_DIR"
    for name in desk desk-ui desk-mcp desk-stop desk-ask desk-agy-hook; do
        if [[ -f "$src_bin/$name" ]]; then
            chmod 755 "$src_bin/$name"
            [[ -L "$BIN_DIR/$name" ]] || ln -s "$src_bin/$name" "$BIN_DIR/$name"
        fi
    done
}

if [[ -n "$LOCAL_ROOT" && -f "$LOCAL_ROOT/bin/desk" && -f "$LOCAL_ROOT/container/Cargo.toml" ]]; then
    echo "Installing agent-desk from local checkout: $LOCAL_ROOT"
    check_links "$LOCAL_ROOT/bin"
    if [[ ! -x "$LOCAL_ROOT/bin/desk-ui" || "${AGENT_DESK_REBUILD:-0}" == "1" ]] ||
       [[ -n "$(find "$LOCAL_ROOT/container/src" "$LOCAL_ROOT/container/Cargo.lock" "$LOCAL_ROOT/container/Cargo.toml" -newer "$LOCAL_ROOT/bin/desk-ui" -print -quit)" ]]; then
        need cargo
        "$LOCAL_ROOT/scripts/build-ui.sh"
    fi
    link_bins "$LOCAL_ROOT/bin"
else
    check_links "$INSTALL_DIR/bin"
    if [[ -L "$INSTALL_DIR" ]] || [[ -d "$INSTALL_DIR" && -n "$(ls -A "$INSTALL_DIR")" ]]; then
        echo "Existing installation at $INSTALL_DIR. Use desk update or select a new AGENT_DESK_HOME." >&2
        exit 1
    fi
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
        base_url="https://github.com/${REPO_SLUG}/releases/latest/download"
    else
        base_url="https://github.com/${REPO_SLUG}/releases/download/${VERSION}"
    fi
    url="${base_url}/${asset}"
    sums_url="${base_url}/SHA256SUMS"

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading ${url}..."
    if ! curl -fsSL "$url" -o "$tmp/$asset"; then
        echo "agent-desk install: failed to download prebuilt release (${url})." >&2
        echo "Build from source instead: git clone https://github.com/${REPO_SLUG}.git && cd agent-desk && ./scripts/install.sh" >&2
        exit 1
    fi
    echo "Verifying SHA256 checksum..."
    if ! curl -fsSL "$sums_url" -o "$tmp/SHA256SUMS"; then
        echo "agent-desk install: failed to download SHA256SUMS (${sums_url})." >&2
        exit 1
    fi
    expected_sha="$(awk -v f="$asset" '$2 == f || $2 == ("*" f) { print $1; exit }' "$tmp/SHA256SUMS")"
    if [[ -z "$expected_sha" ]]; then
        echo "agent-desk install: ${asset} not found in SHA256SUMS." >&2
        exit 1
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        actual_sha="$(sha256sum "$tmp/$asset" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
        actual_sha="$(shasum -a 256 "$tmp/$asset" | awk '{ print $1 }')"
    else
        echo "agent-desk install: missing sha256sum/shasum to verify download." >&2
        exit 1
    fi
    if [[ "$actual_sha" != "$expected_sha" ]]; then
        echo "agent-desk install: SHA256 mismatch for ${asset}!" >&2
        echo "  expected: $expected_sha" >&2
        echo "  actual:   $actual_sha" >&2
        exit 1
    fi
    mkdir -p "$(dirname "$INSTALL_DIR")"
    python3 - "$tmp/$asset" "$INSTALL_DIR" <<'PYTHON'
import os, pathlib, sys, tarfile, tempfile
target = pathlib.Path(sys.argv[2])
with tempfile.TemporaryDirectory(dir=target.parent) as stage, tarfile.open(sys.argv[1]) as archive:
    roots = set()
    for item in archive:
        path = pathlib.PurePosixPath(item.name)
        if not path.parts or path.is_absolute() or ".." in path.parts or not (item.isfile() or item.isdir()):
            raise SystemExit("Invalid release archive member")
        roots.add(path.parts[0])
    if len(roots) != 1:
        raise SystemExit("Expected one release root")
    archive.extractall(stage)
    root = pathlib.Path(stage) / roots.pop()
    for name in ("bin/desk","bin/desk-ui","bin/desk-mcp","bin/desk-stop","bin/desk-ask","bin/desk-agy-hook","tmux/desk.conf","skills/desk/SKILL.md","skills/desk/scripts/handoff","VERSION"):
        if not (root / name).is_file():
            raise SystemExit(f"Missing release file {name}")
    os.replace(root,target)
PYTHON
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
