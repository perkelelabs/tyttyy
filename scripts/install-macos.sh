#!/usr/bin/env bash
# Builds tyttyy (release) on macOS and installs it atomically into
# ${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}/tyttyy.
#   scripts/install-macos.sh [--no-build]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

case "${1:-}" in
    "")
        cargo build --release
        ;;
    --no-build)
        ;;
    *)
        echo "usage: $0 [--no-build]" >&2
        exit 2
        ;;
esac

dest="${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$dest"
tmp="$dest/.tyttyy.tmp.$$"
trap 'rm -f "$tmp"' EXIT
cp "$ROOT/target/release/tyttyy" "$tmp"
chmod 0755 "$tmp"
mv -f "$tmp" "$dest/tyttyy"
echo "installed $dest/tyttyy"
