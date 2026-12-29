# Recipes for macOS (`just macos <recipe>`). They build and test natively on a Mac.

# The same settings as in the justfile: a module does not inherit them.
set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

# Build the debug binary
[macos]
build *args:
    cargo build "$@"

# Build the release binary
[macos]
release *args:
    cargo build --release "$@"

# Run the tests
[macos]
test *args:
    cargo test "$@"

# Run clippy with warnings as errors
[macos]
clippy *args:
    cargo clippy --all-targets -- -D warnings "$@"

# Format the Rust sources
[macos]
fmt:
    cargo fmt

# List the Rust files that `cargo fmt` would change
[macos]
fmt-check:
    cargo fmt --check -- --files-with-diff

# Build release and install for daily use (${TYTTYY_INSTALL_DIR:-~/.local/bin}/tyttyy)
[macos]
install:
    scripts/install-macos.sh
    scripts/check.sh

# Show HEAD, the installed tyttyy binary and version, and running holders
[macos]
check:
    scripts/check.sh

# Remove the installed tyttyy binary (keeps config, state and running holders)
[macos]
uninstall:
    scripts/uninstall.sh
