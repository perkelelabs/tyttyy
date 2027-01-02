# Entry points for the build, test, lint and install scripts.
# `just` lists the recipes. Linux work runs in Podman (scripts/build.sh).
# This file has the recipes that are the same for each platform or that choose by host. The
# recipes of one platform are in the module of that platform (linux.just, macos.just and
# windows.just): `just linux static`. A module names the target, not the host.

# Recipes run in bash whatever the caller's shell is (zsh does not split unquoted words), and
# get their arguments unchanged as "$@". A module does not inherit these settings.
set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

# Linux binary, static musl build, tests and systemd listener
mod linux

# macOS native build, tests and install
mod macos

# Windows host binary, cross-built (`just windows` builds it)
mod windows

[private]
default:
    @just --list --list-submodules

# Build the debug binary for this host (Linux: in Podman; macOS: native)
[macos]
build *args:
    @"{{ just_executable() }}" macos build "$@"

# Build the debug binary for this host (Linux: in Podman; macOS: native)
[linux]
build *args:
    @"{{ just_executable() }}" linux build "$@"

# Build the release binary for this host (Linux: in Podman; macOS: native)
[macos]
release *args:
    @"{{ just_executable() }}" macos release "$@"

# Build the release binary for this host (Linux: in Podman; macOS: native)
[linux]
release *args:
    @"{{ just_executable() }}" linux release "$@"

# Run the tests of this host (Linux: in Podman; macOS: native)
[macos]
test *args:
    @"{{ just_executable() }}" macos test "$@"

# Run the tests of this host (Linux: in Podman; macOS: native)
[linux]
test *args:
    @"{{ just_executable() }}" linux test "$@"

# Run clippy with warnings as errors for this host
[macos]
clippy *args:
    @"{{ just_executable() }}" macos clippy "$@"

# Run clippy with warnings as errors for this host
[linux]
clippy *args:
    @"{{ just_executable() }}" linux clippy "$@"

# Run the lint checks: scripts, fmt, clippy
lint *checks:
    scripts/lint.sh "$@"

# Format the Rust sources
[macos]
fmt: macos::fmt

# Format the Rust sources
[linux]
fmt: linux::fmt

# List the Rust files that `cargo fmt` would change
[macos]
fmt-check: macos::fmt-check

# List the Rust files that `cargo fmt` would change
[linux]
fmt-check: linux::fmt-check

# Build release and install for daily use (macOS, Linux: ~/.local/bin/tyttyy; WSL: in Windows)
[macos]
install: macos::install

# Build release and install for daily use (macOS, Linux: ~/.local/bin/tyttyy; WSL: in Windows)
[linux]
install:
    @if command -v wslpath > /dev/null; then target=windows; else target=linux; fi; \
        "{{ just_executable() }}" "$target" install

# Build static musl binary and install for daily use (Linux)
[linux]
install-static: linux::install-static

# Show HEAD, the installed tyttyy binary and version, running holders and listener state
[macos]
check: macos::check

# Show HEAD, the installed tyttyy binary and version, running holders and listener state
[linux]
check: linux::check

# Remove the installed tyttyy binary (keeps config, state and running holders)
[macos]
uninstall: macos::uninstall

# Remove the installed tyttyy binary (keeps config, state and running holders)
[linux]
uninstall: linux::uninstall

# Install or update the systemd user service for `tyttyy listen` (Linux)
[linux]
listen-install: linux::listen-install

# Remove the systemd user service for `tyttyy listen` (Linux)
[linux]
listen-uninstall: linux::listen-uninstall

# Remove local build artifacts in dist/, build/ and target/windows/
clean:
    rm -rf dist build target/windows
