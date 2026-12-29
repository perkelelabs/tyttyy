#!/usr/bin/env bash
# Lint checks for tyttyy:
#   scripts/lint.sh [scripts|fmt|clippy]...    no argument: all three
#     scripts  shellcheck on scripts/*.sh
#     fmt      cargo fmt --check
#     clippy   cargo clippy --all-targets -- -D warnings
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0" >&2
    exit 2
}

check_scripts() {
    command -v shellcheck >/dev/null || die "shellcheck is not installed"
    shellcheck -x scripts/*.sh
}

check_fmt() {
    if [[ $(uname -s) == Linux ]]; then
        scripts/build.sh fmt --check
    else
        cargo fmt --check
    fi
}

check_clippy() {
    if [[ $(uname -s) == Linux ]]; then
        scripts/build.sh clippy
    else
        cargo clippy --all-targets -- -D warnings
    fi
}

if (($# != 1)); then
    # Run each check in its own process so all failures are reported in one pass.
    checks=("$@")
    failed=()
    ((${#checks[@]})) || checks=(scripts fmt clippy)
    for check in "${checks[@]}"; do
        "$0" "$check" || failed+=("$check")
    done
    ((${#failed[@]} == 0)) || die "lint failed: ${failed[*]}"
    exit 0
fi

case "$1" in
    scripts)
        echo "== scripts"
        check_scripts
        ;;
    fmt)
        echo "== fmt"
        check_fmt
        ;;
    clippy)
        echo "== clippy"
        check_clippy
        ;;
    *)
        usage
        ;;
esac
