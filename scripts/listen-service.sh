#!/usr/bin/env bash
# Installs or removes the systemd user service for `tyttyy listen` (docs/listen.md).
#   scripts/listen-service.sh {install|uninstall}
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
unit_src="$ROOT/contrib/systemd/tyttyy-listen.service"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
unit_dst="$unit_dir/tyttyy-listen.service"
devices="${XDG_CONFIG_HOME:-$HOME/.config}/tyttyy/devices"

case "${1:-}" in
    install)
        mkdir -p "$unit_dir"
        cp "$unit_src" "$unit_dst"
        systemctl --user daemon-reload
        systemctl --user enable tyttyy-listen.service
        systemctl --user restart tyttyy-listen.service
        echo "installed and started $unit_dst"
        if [[ ! -f "$devices" ]]; then
            echo "note: create $devices with allowed Tailscale devices (see docs/listen.md)"
        fi
        ;;
    uninstall)
        systemctl --user disable --now tyttyy-listen.service 2>/dev/null || true
        if [[ -e "$unit_dst" ]]; then
            rm -f "$unit_dst"
            systemctl --user daemon-reload
            echo "removed $unit_dst"
        else
            echo "not installed at $unit_dst"
        fi
        ;;
    *)
        echo "usage: $0 {install|uninstall}" >&2
        exit 2
        ;;
esac
