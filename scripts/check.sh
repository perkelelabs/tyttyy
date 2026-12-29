#!/usr/bin/env bash
# Shows git HEAD, the installed tyttyy binary and version, running holders, and listener state.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
dest="${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}/tyttyy"

if head=$(git -C "$ROOT" rev-parse --short=10 HEAD 2>/dev/null); then
    echo "HEAD:      git $head"
fi

if [[ -x "$dest" ]]; then
    version=$("$dest" --version 2>/dev/null || echo "failed to run")
    echo "installed: $dest  $version"
elif bin=$(command -v tyttyy 2>/dev/null); then
    version=$("$bin" --version 2>/dev/null || echo "failed to run")
    echo "installed: $bin  $version (not in ${TYTTYY_INSTALL_DIR:-$HOME/.local/bin})"
else
    echo "installed: none"
fi

holders=$(pgrep -fc -- "tyttyy __holder" 2>/dev/null || true)
echo "holders:   ${holders:-0} running"

if [[ $(uname -s) == Linux ]] && command -v systemctl >/dev/null; then
    unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/tyttyy-listen.service"
    if [[ -f "$unit" ]]; then
        state=$(systemctl --user is-active tyttyy-listen.service 2>/dev/null || true)
        echo "listener:  systemd ${state:-unknown} ($unit)"
    else
        procs=$(pgrep -fc -- "tyttyy listen" 2>/dev/null || true)
        echo "listener:  no systemd unit (${procs:-0} process running)"
    fi
else
    procs=$(pgrep -fc -- "tyttyy listen" 2>/dev/null || true)
    echo "listener:  ${procs:-0} process running"
fi
