#!/usr/bin/env bash
# Removes the installed tyttyy binary. Keeps config, state, systemd unit and running holders.
set -euo pipefail

dest="${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}/tyttyy"
state="${TYTTYY_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/tyttyy}"
config="${XDG_CONFIG_HOME:-$HOME/.config}/tyttyy"

echo "Removes: $dest"
echo "Keeps:"
echo "  the config: $config"
echo "  the state and sockets: $state"
echo "  running holders (they run until their programs end)"
if [[ $(uname -s) == Linux ]]; then
    echo "  the systemd user service (remove it with: just listen-uninstall)"
fi

if [[ -e "$dest" || -L "$dest" ]]; then
    rm -f "$dest"
    echo "removed $dest"
else
    echo "not installed at $dest"
fi
