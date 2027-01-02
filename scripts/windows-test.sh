#!/usr/bin/env bash
# Runs the tests of a cross-build in the Windows that this WSL runs on.
#   scripts/windows-test.sh [argument]...    the arguments go to each test program
# The programs run at the same time, in a folder of %TEMP% that the script removes. Each one
# has 120 seconds.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TRIPLE=x86_64-pc-windows-msvc
LIMIT=120

die() {
    echo "error: $*" >&2
    exit 1
}

command -v wslpath >/dev/null ||
    die "this works only in WSL. Use 'cargo test' in Windows"
system="$(wslpath -u 'C:/')Windows/System32"

cd "$ROOT"
list=$(CARGO_TARGET_DIR=target/windows cargo xwin test --no-run --target "$TRIPLE" 2>&1) || {
    echo "$list" >&2
    die "the tests do not build"
}
scripts/fetch-conpty.sh "$TRIPLE" debug
mapfile -t programs < <(sed -n 's/^ *Executable .*(\(.*\.exe\))$/\1/p' <<<"$list")
((${#programs[@]})) || die "cargo built no test programs"

temp=$(cd "$system" && ./cmd.exe /d /c 'echo %TEMP%' </dev/null | tr -d '\r')
[[ -n "$temp" ]] || die "Windows did not give its folder for temporary files"
# Short: the tests make sockets in this folder, and their paths have a limit of 108 bytes.
dir="$(wslpath -u "$temp")/tt-$$"
mkdir "$dir"

# Stops the programs in the folder of this run, and no other ones: the user can have sessions.
# Prints each one.
stop_programs() (
    cd "$system"
    # shellcheck disable=SC2016 # The variables are for PowerShell.
    ./WindowsPowerShell/v1.0/powershell.exe -NoProfile -NonInteractive -Command '
        $folder = "'"$(wslpath -w "$dir")"'\"
        Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith($folder, "OrdinalIgnoreCase") } |
            ForEach-Object { "$($_.Id) $($_.Path)"; Stop-Process -Id $_.Id -Force }
    ' </dev/null | tr -d '\r'
)

cleanup() {
    local left
    left=$(stop_programs) || true
    [[ -z "$left" ]] || printf 'stopped programs that a test left:\n%s\n' "$left" >&2
    # A program that just ended can hold its file for a moment.
    for _ in {1..20}; do
        rm -rf "$dir" 2>/dev/null && return
        sleep 0.25
    done
    echo "kept $dir: a process still uses it" >&2
}
trap cleanup EXIT

cp "target/windows/$TRIPLE/debug/tyttyy.exe" "${programs[@]}" "$dir/"
cp -R "target/windows/$TRIPLE/debug/tyttyy-conpty" "$dir/"

export TYTTYY_TEST_EXE="$dir/tyttyy.exe" TMP="$dir" TEMP="$dir"
export WSLENV="${WSLENV:+$WSLENV:}TYTTYY_TEST_EXE/p:TMP/p:TEMP/p"
cd "$dir"
names=()
pids=()
for program in "${programs[@]}"; do
    name=$(basename "$program")
    timeout "$LIMIT" "./$name" "$@" </dev/null >"$name.log" 2>&1 &
    names+=("$name")
    pids+=("$!")
done
failed=()
for index in "${!names[@]}"; do
    name="${names[index]}"
    status=0
    wait "${pids[index]}" || status=$?
    # Most programs have tests for only one platform.
    if ((status != 0)) || ! grep -q '^running 0 tests' "$name.log"; then
        echo "== $name"
        tr -d '\r' <"$name.log"
    fi
    if ((status == 124)); then
        failed+=("$name (no end after $LIMIT s)")
    elif ((status != 0)); then
        failed+=("$name")
    fi
done
((${#failed[@]} == 0)) || die "failed: ${failed[*]}"
