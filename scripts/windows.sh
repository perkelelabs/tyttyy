#!/usr/bin/env bash
# Installs, shows or removes tyttyy.exe in the Windows that this WSL runs on.
#   scripts/windows.sh install [triple]   copy the release build of `just windows build`
#   scripts/windows.sh check              show the installed binary, holders and listeners
#   scripts/windows.sh uninstall          remove the binary (keeps config, state and holders)
# The folder is %USERPROFILE%\.local\bin. TYTTYY_WINDOWS_INSTALL_DIR replaces it, as a path
# of WSL such as /mnt/c/tools.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
    exit 2
}

# Runs a PowerShell command in Windows. It starts in C:\, because a Windows program cannot
# use each Linux folder as its working directory.
powershell() (
    cd "$(wslpath -u 'C:/')" || exit
    exe=$(command -v powershell.exe ||
        echo "$PWD/Windows/System32/WindowsPowerShell/v1.0/powershell.exe")
    "$exe" -NoProfile -NonInteractive -Command \
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $1" </dev/null | tr -d '\r'
)

# Windows cannot delete or replace a program that runs, but it can rename it. The old copies
# go away at the first install or uninstall after their last process ended.
remove_old() {
    local old
    for old in "$dest".old.*; do
        [[ -e "$old" ]] || continue
        rm -f "$old" 2>/dev/null || echo "kept $old: a process still uses it"
    done
}

install_exe() {
    local triple="${1:-x86_64-pc-windows-msvc}"
    local built="$ROOT/target/windows/$triple/release/tyttyy.exe"
    [[ -f "$built" ]] || die "$built is not there: run 'just windows build $triple'"

    mkdir -p "$dir"
    tmp="$dir/.tyttyy.tmp.$$.exe"
    trap 'rm -f "$tmp"' EXIT
    cp "$built" "$tmp"
    "$tmp" --version >/dev/null || die "the new tyttyy.exe does not start. Nothing changed"

    local old=""
    if [[ -e "$dest" ]]; then
        old="$dest.old.$(date +%s).$$"
        mv "$dest" "$old" || die "cannot rename $dest. Nothing changed"
    fi
    if ! mv "$tmp" "$dest"; then
        [[ -z "$old" ]] || mv "$old" "$dest"
        die "cannot write $dest. The old version is still there"
    fi
    echo "installed $dest"
    remove_old
    echo "Holders and listeners that run continue with the old version."
    if [[ -n "${TYTTYY_WINDOWS_INSTALL_DIR:-}" ]]; then
        echo "pytty on this Windows uses it for its tabs when the folder is on PATH."
    else
        echo "pytty on this Windows uses it for its tabs from its next start."
    fi
}

check() {
    local head processes
    if head=$(git -C "$ROOT" rev-parse --short=10 HEAD 2>/dev/null); then
        echo "HEAD:      git $head"
    fi
    if [[ -f "$dest" ]]; then
        echo "installed: $(wslpath -w "$dest")  $("$dest" --version | tr -d '\r' || echo "failed to run")"
    else
        echo "installed: none in $dir"
    fi
    # Without administrator rights, Windows hides the command line of an elevated process.
    processes=$(powershell "Get-CimInstance Win32_Process -Filter \"Name='tyttyy.exe'\" |
        ForEach-Object { \"pid \$(\$_.ProcessId) \$(\$_.CommandLine)\" }")
    echo "holders:   $(grep -c ' __holder' <<<"$processes" || true) running"
    echo "listener:  $(grep -cE 'tyttyy(\.exe)?"? +listen' <<<"$processes" || true) process running"
}

uninstall() {
    echo "Removes: $dest"
    cat <<'END'
Keeps the config (%APPDATA%\tyttyy), the state (%LOCALAPPDATA%\tyttyy), running holders, and
the logon task tyttyy-listen (docs/windows.md).
END
    if [[ -e "$dest" ]]; then
        mv "$dest" "$dest.old.$(date +%s).$$"
        echo "removed $dest"
    else
        echo "not installed at $dest"
    fi
    remove_old
}

command -v wslpath >/dev/null ||
    die "this works only in WSL. Run it in WSL on the Windows computer that gets tyttyy"
if [[ -n "${TYTTYY_WINDOWS_INSTALL_DIR:-}" ]]; then
    dir="$TYTTYY_WINDOWS_INSTALL_DIR"
else
    # shellcheck disable=SC2016 # $env is for PowerShell.
    profile=$(powershell '$env:USERPROFILE') || die "WSL cannot start Windows programs"
    [[ -n "$profile" ]] || die "Windows did not give the folder of the user"
    dir="$(wslpath -u "$profile")/.local/bin"
fi
dest="$dir/tyttyy.exe"

case "${1:-}" in
    install)
        (($# <= 2)) || usage
        install_exe "${2:-}"
        ;;
    check)
        (($# == 1)) || usage
        check
        ;;
    uninstall)
        (($# == 1)) || usage
        uninstall
        ;;
    *)
        usage
        ;;
esac
