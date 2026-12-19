#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${PYTTYD_BUILD_IMAGE:-localhost/pytty-linux:dev}"
TARGET_VOLUME="${PYTTYD_TARGET_VOLUME:-pyttyd-target}"

SECURITY_OPT=()
[[ -f /sys/fs/selinux/enforce ]] && SECURITY_OPT=(--security-opt label=disable)

run_container() {
    podman run --rm --ulimit core=0 ${SECURITY_OPT[@]+"${SECURITY_OPT[@]}"} \
        -v "$ROOT:/src" \
        -v pytty-cargo-registry:/usr/local/cargo/registry \
        -v pytty-cargo-git:/usr/local/cargo/git \
        -v pytty-zig-cache:/root/.cache/zig \
        -v pytty-ghostty-cache:/root/.cache/pytty \
        -v "$TARGET_VOLUME:/target" \
        -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-auto}" \
        -w /src "$IMAGE" "$@"
}

cmd="${1:-build}"
shift || true

case "$cmd" in
    build)
        run_container cargo build "$@"
        ;;
    release)
        run_container cargo build --release "$@"
        ;;
    test)
        run_container cargo test "$@"
        ;;
    clippy)
        run_container cargo clippy --all-targets -- -D warnings "$@"
        ;;
    fmt)
        run_container cargo fmt "$@"
        ;;
    cargo)
        run_container cargo "$@"
        ;;
    install)
        run_container cargo build --release
        dest="${PYTTYD_INSTALL_DIR:-$HOME/.local/bin}"
        mkdir -p "$dest"
        tmp="$dest/.pyttyd.tmp.$$"
        run_container cat /target/release/pyttyd > "$tmp"
        chmod 0755 "$tmp"
        mv -f "$tmp" "$dest/pyttyd"
        echo "installed $dest/pyttyd"
        ;;
    *)
        echo "usage: $0 {build|release|test|clippy|fmt|cargo <args>|install}" >&2
        exit 2
        ;;
esac
