#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cargo build --locked --release --manifest-path "$ROOT/container/Cargo.toml"
tmp="$ROOT/bin/desk-ui.partial.$$"
cp "$ROOT/container/target/release/desk-ui" "$tmp"
chmod 755 "$tmp"
mv -f "$tmp" "$ROOT/bin/desk-ui"
ls -lh "$ROOT/bin/desk-ui"
