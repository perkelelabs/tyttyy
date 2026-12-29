#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${TYTTYY_BUILD_IMAGE:-localhost/pytty-linux:dev}"
MUSL_IMAGE="${TYTTYY_MUSL_IMAGE:-localhost/tyttyy-musl:dev}"
TARGET_VOLUME="${TYTTYY_TARGET_VOLUME:-tyttyy-target}"

SECURITY_OPT=()
[[ -f /sys/fs/selinux/enforce ]] && SECURITY_OPT=(--security-opt label=disable)

run_container() {
    local img="$1"
    shift
    podman run --rm --network=host --ulimit core=0 ${SECURITY_OPT[@]+"${SECURITY_OPT[@]}"} \
        -v "$ROOT:/src" \
        -v pytty-cargo-registry:/usr/local/cargo/registry \
        -v pytty-cargo-git:/usr/local/cargo/git \
        -v pytty-zig-cache:/root/.cache/zig \
        -v pytty-ghostty-cache:/root/.cache/pytty \
        -v "$TARGET_VOLUME:/target" \
        -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-auto}" \
        -e TYTTYY_OLD_BINARY \
        -w /src "$img" "$@"
}

# The build image is that of pytty (Rust and the Zig version that libghostty-vt needs).
ensure_image() {
    if ! podman image exists "$IMAGE"; then
        podman build -t "$IMAGE" -f docker/linux.Dockerfile https://github.com/perkelelabs/pytty.git
    fi
}

ensure_musl_image() {
    if ! podman image exists "$MUSL_IMAGE"; then
        podman build -f "$ROOT/docker/musl.Dockerfile" -t "$MUSL_IMAGE" "$ROOT/docker"
    fi
}

cmd="${1:-build}"
shift || true
ensure_image

case "$cmd" in
    build)
        run_container "$IMAGE" cargo build "$@"
        ;;
    release)
        run_container "$IMAGE" cargo build --release "$@"
        ;;
    static)
        ensure_musl_image
        run_container "$MUSL_IMAGE" cargo build --release --target x86_64-unknown-linux-musl "$@"
        ;;
    test)
        run_container "$IMAGE" cargo test "$@"
        ;;
    clippy)
        run_container "$IMAGE" cargo clippy --all-targets -- -D warnings "$@"
        ;;
    fmt)
        run_container "$IMAGE" cargo fmt "$@"
        ;;
    cargo)
        run_container "$IMAGE" cargo "$@"
        ;;
    install)
        run_container "$IMAGE" cargo build --release
        dest="${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}"
        mkdir -p "$dest"
        tmp="$dest/.tyttyy.tmp.$$"
        run_container "$IMAGE" cat /target/release/tyttyy > "$tmp"
        chmod 0755 "$tmp"
        mv -f "$tmp" "$dest/tyttyy"
        echo "installed $dest/tyttyy"
        ;;
    install-static)
        ensure_musl_image
        run_container "$MUSL_IMAGE" cargo build --release --target x86_64-unknown-linux-musl
        dest="${TYTTYY_INSTALL_DIR:-$HOME/.local/bin}"
        mkdir -p "$dest"
        tmp="$dest/.tyttyy.tmp.$$"
        run_container "$MUSL_IMAGE" cat /target/x86_64-unknown-linux-musl/release/tyttyy > "$tmp"
        chmod 0755 "$tmp"
        mv -f "$tmp" "$dest/tyttyy"
        echo "installed static $dest/tyttyy"
        ;;
    *)
        echo "usage: $0 {build|release|static|test|clippy|fmt|cargo <args>|install|install-static}" >&2
        exit 2
        ;;
esac
