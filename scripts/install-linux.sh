#!/usr/bin/env bash
# Builds and installs tyttyy on Linux into ${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}/tyttyy.
# If the tyttyy-listen systemd user service is active, restarts it so new connections use the
# replacement binary; existing holders keep running (KillMode=process, docs/listen.md).
#   scripts/install-linux.sh [--static]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

case "${1:-}" in
    "")
        "$ROOT/scripts/build.sh" install
        ;;
    --static)
        "$ROOT/scripts/build.sh" install-static
        ;;
    *)
        echo "usage: $0 [--static]" >&2
        exit 2
        ;;
esac

if command -v systemctl >/dev/null && systemctl --user is-active --quiet tyttyy-listen.service 2>/dev/null; then
    systemctl --user restart tyttyy-listen.service
    echo "restarted tyttyy-listen.service"
fi
