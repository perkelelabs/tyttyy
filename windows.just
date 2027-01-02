# Recipes for the Windows host binary (`just windows <recipe>`). They cross-build with
# cargo-xwin on macOS and Linux (docs/windows.md).

# The same settings as in the justfile: a module does not inherit them.
set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

windows_target := "x86_64-pc-windows-msvc"

# Cross-build tyttyy.exe (release) with cargo-xwin and get its ConPTY; needs Zig 0.16 and cargo-xwin
build target=windows_target:
    CARGO_TARGET_DIR=target/windows cargo xwin build --release --target "$1"
    scripts/fetch-conpty.sh "$1" release

# Type-check and lint the Windows host build with cargo-xwin
clippy target=windows_target:
    CARGO_TARGET_DIR=target/windows cargo xwin clippy --locked --all-targets --target "$1"

# Build the Windows tests with cargo-xwin (does not execute them on Unix)
test-build target=windows_target:
    CARGO_TARGET_DIR=target/windows cargo xwin test --no-run --target "$1"

# Build the tests in WSL and run them in Windows, such as `just windows test emoji`
[linux]
test *args:
    scripts/windows-test.sh "$@"

# Build tyttyy.exe in WSL, install it in Windows to %USERPROFILE%\.local\bin, and check
[linux]
install target=windows_target: (build target)
    scripts/windows.sh install "$1"
    scripts/windows.sh check

# Show in WSL HEAD, the installed tyttyy.exe and version, running holders and listeners
[linux]
check:
    scripts/windows.sh check

# Remove in WSL the installed tyttyy.exe and its ConPTY (keeps config, state and running holders)
[linux]
uninstall:
    scripts/windows.sh uninstall

# Install the Rust part of the Windows cross toolchain: the MSVC target and cargo-xwin
setup target=windows_target:
    rustup target add "$1"
    cargo install --locked cargo-xwin
