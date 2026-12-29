# Recipes for Linux (`just linux <recipe>`). Builds and tests run in Podman
# (scripts/build.sh), so most of them also run on macOS.

# The same settings as in the justfile: a module does not inherit them.
set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

# Build the debug binary in Podman
build *args:
    scripts/build.sh build "$@"

# Build the release binary in Podman
release *args:
    scripts/build.sh release "$@"

# Build the static x86_64 musl release binary in Podman
static *args:
    scripts/build.sh static "$@"

# Run the tests in Podman
test *args:
    scripts/build.sh test "$@"

# Run clippy with warnings as errors in Podman
clippy *args:
    scripts/build.sh clippy "$@"

# Format the Rust sources in Podman
fmt:
    scripts/build.sh fmt

# List the Rust files that `cargo fmt` would change
fmt-check:
    scripts/build.sh fmt --check -- --files-with-diff

# Run a cargo command in Podman, such as `just linux cargo test --test integration`
cargo *args:
    scripts/build.sh cargo "$@"

# Build release in Podman, install to ${TYTTYY_INSTALL_DIR:-~/.local/bin}/tyttyy, and check
[linux]
install:
    scripts/install-linux.sh
    scripts/check.sh

# Build static musl release in Podman, install to ${TYTTYY_INSTALL_DIR:-~/.local/bin}/tyttyy, and check
[linux]
install-static:
    scripts/install-linux.sh --static
    scripts/check.sh

# Show HEAD, the installed tyttyy binary and version, running holders and listener state
[linux]
check:
    scripts/check.sh

# Remove the installed tyttyy binary (keeps config, state, systemd unit and running holders)
[linux]
uninstall:
    scripts/uninstall.sh

# Install or update the systemd user service for `tyttyy listen` (docs/listen.md)
[linux]
listen-install:
    scripts/listen-service.sh install

# Remove the systemd user service for `tyttyy listen`
[linux]
listen-uninstall:
    scripts/listen-service.sh uninstall

# Show recent logs of the `tyttyy-listen` systemd user service
[linux]
listen-logs *args:
    journalctl --user -u tyttyy-listen "$@"
