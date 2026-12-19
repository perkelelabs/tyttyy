# libghostty-vt-sys (pytty fork)

Raw FFI bindings for libghostty-vt. Vendored from
[libghostty-rs](https://github.com/uzaaft/libghostty-rs) at
`d2036baeb605d31d09a9e2ba6d0c923e04c34d54` (Ghostty `3425025e585a3403340d4dc6d65132f42e05e605`)
and wired in with `[patch]` in the workspace root. Differences from upstream, all marked
`pytty:` in `build.rs`:

- `patches/*.patch` are applied to the fetched Ghostty checkout (the stamp file records
  them, so editing a patch triggers a fresh checkout).
- Cross builds for `*-windows-msvc` from a non-Windows host point Zig at the MSVC CRT and
  Windows SDK downloaded by cargo-xwin (`patches/0001-msvc-cross-libc.patch` applies the
  libc file to msvc compile steps only; Ghostty's own CI cannot cross-compile msvc).
  Override the SDK location with `GHOSTTY_MSVC_SYSROOT` (cargo-xwin layout: `crt/`, `sdk/`).
- `-Dtarget=<arch>-windows-msvc` is passed for every `*-windows-msvc` build, native ones
  included: Zig's native Windows target is the GNU ABI, whose static library cannot link
  into an MSVC binary.
- The Zig optimize mode follows `OPT_LEVEL` instead of `DEBUG`.
- The installed library is cached per user outside the target dir (`PYTTY_GHOSTTY_CACHE`,
  default `pytty/ghostty` in the user's cache directory; `off` disables it), keyed by
  everything that changes its output (`ZigBuild::cache_key`), and copied into `OUT_DIR` on a
  hit. `GHOSTTY_SOURCE_DIR` builds bypass it. See docs/building.md (Core crates).
- When bumping the pin: update `GHOSTTY_COMMIT`, regenerate `src/bindings.rs` with the
  `gen-bindings` tool, re-check the patches and bump the `libghostty-vt` git rev in
  `crates/pytty-vt/Cargo.toml` to the matching libghostty-rs commit. When the test
  `the_snapshot_format_is_version_1` of `pytty-vt` fails, the snapshot format changed: say
  so in the commit message, because the snapshots of running programs do not decode after
  the update.

Upstream notes:

- Fetches and builds `libghostty-vt.a` from ghostty sources via Zig by default.
- Exposes checked-in generated bindings in `src/bindings.rs`.
- Static linking is the baseline rather than a Cargo feature. Enable the
  additive `link-dynamic` feature to link the shared library instead.
- Set `GHOSTTY_SOURCE_DIR` to force the build to use a local Ghostty checkout.
- Set `GHOSTTY_ZIG_SYSTEM_DIR` to force Zig package resolution through a
  pre-fetched `zig build --system` directory. This is intended for Nix and other
  sandboxed package managers that cannot fetch during build scripts.
- Vendored builds target Zig's portable `baseline` CPU by default. Set
  `LIBGHOSTTY_VT_SYS_CPU` to `native`, a named CPU model such as `x86_64_v3`, or
  another Zig CPU expression to optimize for known deployment hardware.
- Set `LIBGHOSTTY_VT_SYS_OPTIMIZE` to `Debug`, `ReleaseSafe`, `ReleaseFast`, or
  `ReleaseSmall` to override the Zig optimize mode used by vendored builds.
- iOS targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`) build through
  ghostty's xcframework emit instead of a flat cross build. This requires a
  macOS host with Xcode and the iOS SDK installed, and supports static linking
  only. The simulator library is arm64-only (what simulators run on Apple
  silicon), so `x86_64-apple-ios` is not supported.
- If the `pkg-config` feature is enabled, the build will use an installed
  `libghostty-vt` found through `pkg-config` only when `GHOSTTY_SOURCE_DIR` is
  unset. With the default static link mode, it probes Ghostty's
  `libghostty-vt-static` pkg-config module instead.
- libghostty-vt is pre-1.0, so these bindings do not guarantee compatibility
  with arbitrary installed C API revisions.
